use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::ToolSearchOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::exact_reuse::ExactResultCache;
use crate::tools::exact_reuse::ExactReuseKey;
use spec::create_tool_search_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use bm25::Tokenizer;
use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::TOOL_SEARCH_DEFAULT_LIMIT;
use codex_tools::TOOL_SEARCH_TOOL_NAME;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::task::AbortOnDropHandle;

mod activation;
mod handler_cache;
mod index;
mod result_budget;
pub(crate) mod spec;

pub(crate) use handler_cache::ToolSearchHandlerCache;
use index::ToolSearchDocumentId;
use index::ToolSearchIndex;
use index::ToolSearchNameIndex;
use index::ToolSearchQueryTerms;
use index::ToolSearchTokenizer;
use index::loadable_tool_spec_diversity_count;
use index::matches_source;
use index::promote_exact_name_matches;
use index::tool_search_info_diversity_count;
use result_budget::loadable_tool_names;
use result_budget::tool_search_cache_entry_fits_budget;

const MAX_TOOL_SEARCH_RESULT_CACHE: usize = 32;
const MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES: usize = 256 * 1024;
// Tool-search outputs stay in model-visible history. Keep ordinary serialized
// results near a 1,536-token projection (using the core's 4 bytes/token estimate).
const MAX_TOOL_SEARCH_RESULT_BYTES: usize = 6 * 1024;
const MAX_TOOL_SEARCH_QUERY_BYTES: usize = 4 * 1024;
const MAX_TOOL_SEARCH_LIMIT: usize = 64;
const TOOL_SEARCH_CANDIDATE_MULTIPLIER: usize = 3;
// BM25 ranks results but has no corpus-independent absolute cutoff. Require
// at least half of the indexed capability terms before exposing a schema. Unknown
// task entities are not negative capability evidence. One recognized term
// qualifies even when the query also names an unknown task entity.
const MIN_TOOL_ACTIVATION_RELEVANCE: f32 = 0.5;

#[derive(Clone)]
pub struct ToolSearchHandler {
    search_infos: Arc<[ToolSearchInfo]>,
    cache_context: serde_json::Value,
    inventory_revision: [u8; 32],
    name_indexes: Arc<[ToolSearchNameIndex]>,
    exact_name_index: Arc<HashMap<String, Vec<ToolSearchDocumentId>>>,
    folded_name_index: Arc<HashMap<String, Vec<String>>>,
    namespace_member_indexes: Arc<HashMap<ToolSearchDocumentId, (Vec<ToolSearchInfo>, ToolSearchIndex)>>,
    spec: ToolSpec,
    search_index: Arc<ToolSearchIndex>,
    result_cache: Arc<ExactResultCache<ToolSearchReuseKey, ToolSearchResult>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolSearchQueryKey {
    query: String,
    limit: usize,
    source: Option<String>,
}

// Inventory and access configuration are revalidated by get_or_build before
// this immutable handler can be used by the current router.
type ToolSearchReuseKey = ExactReuseKey<ToolSearchQueryKey, [u8; 32], &'static str, [u8; 32]>;

#[derive(Clone, Debug, PartialEq)]
struct ToolSearchResult {
    enumeration_complete: bool,
    tools: Vec<LoadableToolSpec>,
    serialized_tools: Vec<serde_json::Value>,
    activation_tools: Vec<ToolName>,
    supplemental_tools: Vec<ToolName>,
    unactivated_matches: Vec<String>,
    unmatched_identifiers: Vec<String>,
    omitted_result_count: usize,
    encoded_tools_len: usize,
    exact_name_ambiguity: Option<serde_json::Value>,
}

impl Default for ToolSearchResult {
    fn default() -> Self {
        Self {
            enumeration_complete: true,
            tools: Vec::new(),
            serialized_tools: Vec::new(),
            activation_tools: Vec::new(),
            supplemental_tools: Vec::new(),
            unactivated_matches: Vec::new(),
            unmatched_identifiers: Vec::new(),
            omitted_result_count: 0,
            encoded_tools_len: 2,
            exact_name_ambiguity: None,
        }
    }
}

impl ToolSearchHandler {

    pub(crate) fn search_infos(&self) -> &[ToolSearchInfo] {
        &self.search_infos
    }

    fn new_with_fingerprint(
        search_infos: Arc<[ToolSearchInfo]>,
        cache_context: serde_json::Value,
        inventory_revision: [u8; 32],
    ) -> Self {
        let name_indexes: Arc<[ToolSearchNameIndex]> =
            search_infos.iter().map(ToolSearchNameIndex::new).collect();
        let mut exact_name_index = HashMap::<String, Vec<ToolSearchDocumentId>>::new();
        for (index, names) in name_indexes.iter().enumerate() {
            for name in &names.entry_names {
                exact_name_index
                    .entry(name.clone())
                    .or_default()
                    .push(ToolSearchDocumentId(index));
            }
        }
        let spec = create_tool_search_tool(TOOL_SEARCH_DEFAULT_LIMIT);
        let search_index = Arc::new(ToolSearchIndex::new(&search_infos));
        let mut folded_name_index = HashMap::<String, Vec<String>>::new();
        for name in exact_name_index.keys() {
            folded_name_index.entry(name.to_lowercase()).or_default().push(name.clone());
        }
        for names in folded_name_index.values_mut() {
            names.sort();
        }
        let namespace_member_indexes = search_infos.iter().enumerate().filter_map(|(id, info)| {
            let LoadableToolSpec::Namespace(namespace) = info.entry.output.as_ref() else {
                return None;
            };
            // Single-callable namespaces never enter the member-ranking branch.
            if namespace.tools.len() <= 1 {
                return None;
            }
            let members = namespace.tools.iter().map(|member| {
                let ResponsesApiNamespaceTool::Function(tool) = member;
                let mut member = info.clone();
                member.entry.search_text = codex_tools::namespace_member_search_text(
                    &namespace.name, &namespace.description, tool);
                member
            }).collect::<Vec<_>>();
            let index = ToolSearchIndex::new_with_callable_texts(&members, namespace.tools.iter().map(|member| {
                let ResponsesApiNamespaceTool::Function(tool) = member;
                codex_tools::ToolSearchEntry::callable_function_search_text(tool)
            }));
            Some((ToolSearchDocumentId(id), (members, index)))
        }).collect();

        Self {
            search_infos,
            cache_context,
            inventory_revision,
            name_indexes,
            exact_name_index: Arc::new(exact_name_index),
            folded_name_index: Arc::new(folded_name_index),
            namespace_member_indexes: Arc::new(namespace_member_indexes),
            spec,
            search_index,
            result_cache: Arc::new(ExactResultCache::new(
                MAX_TOOL_SEARCH_RESULT_CACHE,
                MAX_TOOL_SEARCH_RESULT_CACHE * MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES,
            )),
        }
    }
}

impl ToolExecutor<ToolInvocation> for ToolSearchHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL_SEARCH_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        // Every legacy failure precedes activation and context queueing; the
        // local search only fills its own result cache.
        Box::pin(async move {
            self.handle_call(invocation)
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl ToolSearchHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session: _,
            payload,
            step_context,
            cancellation_token,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let args = match payload {
            ToolPayload::ToolSearch { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::Fatal(format!(
                    "{TOOL_SEARCH_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let key = self.resolved_query_key(&args.query, args.limit)?;
        let cancelled =
            || FunctionCallError::RespondToModel("tool search was cancelled".to_string());
        if cancellation_token.is_cancelled() {
            return Err(cancelled());
        }
        // Reject invalid requests before scheduling CPU work. The shared index
        // and cache stay off the async worker even when a search is contended.
        let handler = self.clone();
        let span = tracing::Span::current();
        let mut search = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
            span.in_scope(|| handler.search_resolved(key))
        }));
        let result = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return Err(cancelled());
            }
            result = &mut search => result.map_err(|error| {
                FunctionCallError::Fatal(format!("tool search task failed: {error}"))
            })??,
        };
        if cancellation_token.is_cancelled() {
            return Err(cancelled());
        }
        // The runtime catalog already retains authoritative callable contracts.
        // Omitted/compacted contracts resolve locally in the same cell; never
        // bypass the search budget by republishing them as developer history.
        // Search runs inside Code Mode, so its activations enable calls in the
        // same executing cell; the result carries all diagnostics, with no side writes.
        turn.activate_deferred_tools(result.activation_tools.iter().cloned());
        let returned_names = result
            .tools
            .iter()
            .flat_map(loadable_tool_names)
            .collect::<HashSet<_>>();
        Ok(boxed_tool_output(ToolSearchOutput {
            search_complete: self.search_complete(&result),
            tools: result.serialized_tools.clone(),
            omitted_result_count: result.omitted_result_count,
            activated_omitted_tools: result
                .activation_tools
                .iter()
                .filter(|name| {
                    !returned_names.contains(*name) || result.supplemental_tools.contains(name)
                })
                .map(|name| match &name.namespace {
                    Some(namespace) => format!("{namespace}.{}", name.name),
                    None => name.name.clone(),
                })
                .collect(),
            unactivated_matches: result.unactivated_matches.clone(),
            unmatched_identifiers: result.unmatched_identifiers.clone(),
            exact_name_ambiguity: result.exact_name_ambiguity.clone(),
        }))
    }
}

impl CoreToolRuntime for ToolSearchHandler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::ToolSearch { .. })
    }
}

impl ToolSearchHandler {
    fn identity_query_key(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<ToolSearchQueryKey, FunctionCallError> {
        let mut key = validate_tool_search_query(query, limit)?;
        if !self.exact_name_index.contains_key(&key.query) {
            let folded = key.query.to_lowercase();
            let alternatives = self.folded_name_index.get(&folded).into_iter().flatten()
                .filter(|name| self.exact_name_index.get(*name).is_some_and(|ids| {
                    ids.iter().any(|id| matches_source(id.info(&self.search_infos), key.source.as_deref()))
                }))
                .map(String::as_str).collect::<Vec<_>>();
            match alternatives.as_slice() {
                [name] => key.query = (*name).to_owned(),
                // Preserve exact identities within batches and mixed queries;
                // lowercasing them can select a different callable.
                [] if key
                    .query
                    .split_whitespace()
                    .any(|term| self.exact_name_index.contains_key(term)) => {}
                [] => key.query = folded,
                _ => {
                    return Err(FunctionCallError::RespondToModel(format!(
                        "Ambiguous case-folded tool identity; use exact casing: {}",
                        alternatives.join(", ")
                    )));
                }
            }
        }
        Ok(key)
    }

    fn identity_query_terms(&self, query: &str) -> Vec<String> {
        query
            .split_whitespace()
            .filter(|term| !term.starts_with('+'))
            .flat_map(|term| {
                if self.exact_name_index.contains_key(term) {
                    vec![term.to_string()]
                } else {
                    ToolSearchTokenizer.tokenize(term)
                }
            })
            .collect()
    }

    fn resolved_query_key(
        &self,
        query: &str,
        requested: Option<usize>,
    ) -> Result<ToolSearchQueryKey, FunctionCallError> {
        let mut key =
            self.identity_query_key(query, requested.unwrap_or(TOOL_SEARCH_DEFAULT_LIMIT))?;
        if requested.is_some() {
            return Ok(key);
        }
        let names = self
            .exact_name_index
            .get(&key.query)
            .into_iter()
            .flatten()
            .filter(|id| matches_source(id.info(&self.search_infos), key.source.as_deref()))
            .flat_map(|id| {
                let selected = id
                    .name_index(&self.name_indexes)
                    .output_names_for(&key.query);
                loadable_tool_names(id.info(&self.search_infos).entry.output.as_ref())
                    .into_iter()
                    .filter(move |name| {
                        selected.is_some_and(|selected| selected.contains(&name.name))
                    })
            })
            .collect::<HashSet<_>>();
        if names.len() == 1 {
            key.limit = 1;
        }
        Ok(key)
    }



    fn is_identity_list(&self, query: &str) -> bool {
        query.split_whitespace().all(|term| {
            self.exact_name_index.contains_key(term)
                || (term.contains('_') && !term.starts_with('+'))
        })
    }

    fn search_resolved(
        &self,
        key: ToolSearchQueryKey,
    ) -> Result<Arc<ToolSearchResult>, FunctionCallError> {
        let limit = key.limit;
        if key.source.is_some()
            && !self
                .search_infos
                .iter()
                .any(|info| matches_source(info, key.source.as_deref()))
        {
            let scopes = self
                .search_infos
                .iter()
                .map(spec::canonical_source)
                .collect::<std::collections::BTreeSet<_>>();
            let mut bytes = 0;
            let alternatives = scopes
                .iter()
                .take(16)
                .filter_map(|scope| {
                    bytes += scope.len() + 7;
                    (bytes <= 1024).then(|| format!("source:{scope}"))
                })
                .collect::<Vec<_>>();
            return Err(FunctionCallError::RespondToModel(format!(
                "No callable source `{}` exists in the current inventory. Use canonical scope tokens, not display names. Available: {} ({} omitted). Shared namespaces may contain multiple connectors.",
                key.source.as_deref().unwrap_or_default(),
                alternatives.join(", "),
                scopes.len() - alternatives.len(),
            )));
        }
        let query = self.search_index.query_terms(&key.query, &self.exact_name_index);
        let query_terms = &query.tokens;
        let in_scope = |name: &str| {
            self.exact_name_index.get(name).is_some_and(|ids| {
                ids.iter().any(|id| matches_source(id.info(&self.search_infos), key.source.as_deref()))
            })
        };
        // Check scope for each explicit name, even when another member of
        // the same batch is missing globally. Keep capability queries ranked.
        let identity_list = query.source_qualifiers.is_empty() && self.is_identity_list(&key.query);
        let named_batch = key.source.is_some() && identity_list;
        let missing_names = if named_batch {
            key.query.split_whitespace().filter(|name| !in_scope(name)).map(str::to_owned).collect()
        } else if self.exact_name_index.contains_key(&key.query) {
            Vec::new()
        } else {
            key.query
                .split_whitespace()
                .filter(|term| !term.starts_with('+'))
                .filter(|term| !self.exact_name_index.contains_key(*term))
                .flat_map(|term| ToolSearchTokenizer.tokenize(term))
                .filter(|term| {
                    term.contains('_')
                        && !query.source_qualifiers.contains(term)
                        && !self.exact_name_index.contains_key(term)
                })
                .collect::<Vec<_>>()
        };
        // A partially available batch of names can return its exact members
        // without making the model repeat each lookup. Missing names remain
        // diagnostics, never fuzzy substitutes or activation candidates.
        let partial_name_lookup = !missing_names.is_empty()
            && query.source_qualifiers.is_empty()
            && key.query.split_whitespace().count() > 1
            && (identity_list || query_terms.iter().all(|term| term.contains('_')))
            && key.query.split_whitespace().any(in_scope);
        // Wholly missing name lookups remain strict. Mixed capability queries
        // may contain project/account/file identifiers.
        if !missing_names.is_empty()
            && !partial_name_lookup
            && query.source_qualifiers.is_empty()
            && (named_batch || key.query.split_whitespace().count() == 1
                || query_terms.iter().all(|term| term.contains('_')))
        {
            // Eager native tools are outside this deferred index. Give a
            // conditional call hint without implying the tool is available.
            let guidance = if key.source.is_none() && key.query == "read_file" {
                "If `read_file` is in your tool list, call it directly; this search does not load it."
            } else {
                "Use plain-language capability terms to search for alternatives."
            };
            return Err(FunctionCallError::RespondToModel(format!(
                "No deferred tool by these exact names exists in the selected scope: {}. {guidance}",
                missing_names
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            )));
        }
        if self.search_infos.is_empty() {
            return Ok(self.finish_search(key, ToolSearchResult {
                unmatched_identifiers: missing_names,
                ..Default::default()
            }, &query));
        }

        if let Some(result) = self.cached_search_result(&key) {
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    normalized_query_bytes = key.query.len(),
                    effective_limit = limit,
                    cache_hit = true,
                    output_tool_count = result.tools.len(),
                    output_source_count = loadable_tool_spec_diversity_count(&result.tools),
                    omitted_result_count = result.omitted_result_count,
                    "tool search completed"
                );
            }
            return Ok(result);
        }

        let mut seen_exact = HashSet::new();
        let explicit_names = key.query.split_whitespace().collect::<Vec<_>>();
        let explicit_multi_name = explicit_names.len() > 1
            && explicit_names.iter().all(|term| in_scope(term));
        let identity_terms = self.identity_query_terms(&key.query);
        let exact_terms = if self.exact_name_index.contains_key(&key.query) {
            vec![key.query.as_str()]
        } else if explicit_multi_name || partial_name_lookup {
            explicit_names
                .into_iter()
                .chain(identity_terms.iter().map(String::as_str))
                .collect()
        } else {
            Vec::new()
        };
        let exact_matches = exact_terms
            .into_iter()
            .filter_map(|term| self.exact_name_index.get(term))
            .flatten()
            .copied()
            .filter(|id| matches_source(id.info(&self.search_infos), key.source.as_deref()))
            .filter(|id| {
                self.search_index.matches_source_qualifiers(&query, *id)
                    && self.search_index.matches_required_callables(&query, *id)
            })
            .filter(|id| seen_exact.insert(*id))
            .collect::<Vec<_>>();
        if partial_name_lookup || explicit_multi_name {
            // Name-only requests select exact identities, not ranked substitutes
            // that happen to share their case-folded capability terms.
            let mut result = self.search_output_tools(
                exact_matches.iter().copied(),
                Some(&key.query),
                &query,
                limit,
                key.source.as_deref(),
            )?;
            result.unmatched_identifiers = missing_names;
            return Ok(self.finish_search(key, result, &query));
        }
        if exact_matches.len() == 1 && limit == 1 {
            let mut result = self.search_output_tools(
                exact_matches.iter().copied(),
                Some(&key.query),
                &query,
                limit,
                key.source.as_deref(),
            )?;
            if result.omitted_result_count == 0 && !result.tools.is_empty() {
                result.unmatched_identifiers = missing_names;
                return Ok(self.finish_search(key, result, &query));
            }
        }
        let exact_match_count = exact_matches.len();
        let candidate_limit = tool_search_candidate_limit(limit, self.search_infos.len());
        let (candidates, weak_candidates) = self.search_index.top_matches(
            &query,
            candidate_limit,
            &self.search_infos,
            key.source.as_deref(),
            &exact_matches,
            |_| true,
        );
        let candidate_count = candidates.len();
        // Reaching the bounded candidate window does not prove exhaustion.
        let candidates_complete = candidate_count < candidate_limit
            || candidate_limit == self.search_infos.len();
        let trace_enabled = tracing::enabled!(tracing::Level::TRACE);
        let candidate_source_count = trace_enabled.then(|| {
            tool_search_info_diversity_count(
                candidates.iter().map(|id| id.info(&self.search_infos)),
            )
        });
        let results =
            promote_exact_name_matches(&self.search_infos, &exact_matches, &candidates, limit);
        let result_count = results.len();
        let result_source_count = trace_enabled.then(|| {
            tool_search_info_diversity_count(results.iter().map(|id| id.info(&self.search_infos)))
        });
        // Preserve the initial diversity selection, but retain ranked candidates
        // to refill slots whose definitions cannot fit the output budget.
        let mut seen = results.iter().copied().collect::<HashSet<_>>();
        let remaining = exact_matches
            .into_iter()
            .chain(candidates)
            .filter(|id| seen.insert(*id));
        let selection = results
            .into_iter()
            .chain(remaining)
            .take(candidate_limit)
            .chain(weak_candidates);
        let mut result = self.search_output_tools(
            selection,
            Some(&key.query),
            &query,
            limit,
            key.source.as_deref(),
        )?;
        result.enumeration_complete &= candidates_complete;
        result.unmatched_identifiers = missing_names;
        if let (Some(candidate_source_count), Some(result_source_count)) =
            (candidate_source_count, result_source_count)
        {
            tracing::trace!(
                normalized_query_bytes = key.query.len(),
                effective_limit = limit,
                cache_hit = false,
                exact_match_count,
                candidate_limit,
                candidate_count,
                candidate_source_count,
                result_count,
                result_source_count,
                output_tool_count = result.tools.len(),
                output_source_count = loadable_tool_spec_diversity_count(&result.tools),
                omitted_result_count = result.omitted_result_count,
                "tool search ranking completed"
            );
        }
        // Incomplete receipts remain retryable, never a deduplication barrier.
        Ok(self.finish_search(key, result, &query))
    }

    fn finish_search(
        &self,
        key: ToolSearchQueryKey,
        mut result: ToolSearchResult,
        query: &ToolSearchQueryTerms,
    ) -> Arc<ToolSearchResult> {
        // Resolve every named identity from the full inventory, not the limited
        // result page. Separate unambiguous batch members from true collisions.
        let mut ambiguous = std::collections::BTreeSet::new();
        let terms = if self.exact_name_index.contains_key(&key.query) {
            vec![key.query.as_str()]
        } else if query.source_qualifiers.is_empty() && self.is_identity_list(&key.query) {
            key.query.split_whitespace().collect()
        } else { Vec::new() };
        for term in terms {
            let names = self.exact_name_index.get(term).into_iter().flatten()
                .filter(|id| matches_source(id.info(&self.search_infos), key.source.as_deref()))
                .flat_map(|id| {
                    let selected = id.name_index(&self.name_indexes).output_names_for(term);
                    loadable_tool_names(id.info(&self.search_infos).entry.output.as_ref()).into_iter()
                        .filter(move |name| selected.is_some_and(|names| names.contains(&name.name)))
                }).collect::<std::collections::BTreeSet<_>>();
            if names.len() > 1 { ambiguous.extend(names); }
        }
        if !ambiguous.is_empty() {
            let mut bytes = 0;
            let alternatives = ambiguous.iter().take(8).map(ToString::to_string).take_while(|name| {
                bytes += name.len(); bytes <= 2048
            }).collect::<Vec<_>>();
            result.exact_name_ambiguity = Some(serde_json::json!({
                "match_count": ambiguous.len(), "omitted_alternative_count": ambiguous.len() - alternatives.len(),
                "qualified_alternatives": alternatives,
            }));
        }
        let result = Arc::new(result);
        tracing::trace!(normalized_query_bytes = key.query.len(), effective_limit = key.limit,
            cache_hit = false, output_tool_count = result.tools.len(),
            output_source_count = loadable_tool_spec_diversity_count(&result.tools),
            omitted_result_count = result.omitted_result_count, "tool search completed");
        self.cache_search_result(key, &result);
        result
    }

    fn cached_search_result(&self, key: &ToolSearchQueryKey) -> Option<Arc<ToolSearchResult>> {
        self.result_cache.get(&self.reuse_key(key.clone()))
    }

    fn cache_search_result(&self, key: ToolSearchQueryKey, result: &Arc<ToolSearchResult>) {
        if !self.search_complete(result) {
            return;
        }
        if !tool_search_cache_entry_fits_budget(&key, result) {
            tracing::trace!(
                normalized_query_bytes = key.query.len(),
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

    fn search_complete(&self, result: &ToolSearchResult) -> bool {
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

fn normalize_tool_search_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn validate_tool_search_query(
    query: &str,
    limit: usize,
) -> Result<ToolSearchQueryKey, FunctionCallError> {
    if query.len() > MAX_TOOL_SEARCH_QUERY_BYTES {
        return Err(FunctionCallError::RespondToModel(format!(
            "query must not exceed {MAX_TOOL_SEARCH_QUERY_BYTES} bytes"
        )));
    }
    if limit == 0 {
        return Err(FunctionCallError::RespondToModel(
            "limit must be greater than zero".to_string(),
        ));
    }
    if limit > MAX_TOOL_SEARCH_LIMIT {
        return Err(FunctionCallError::RespondToModel(format!(
            "limit must not exceed {MAX_TOOL_SEARCH_LIMIT}"
        )));
    }

    let mut source = None;
    let mut terms = Vec::new();
    for term in query.split_whitespace() {
        // A source scope already requires exact membership. Accept the
        // redundant required-term prefix without searching for `source` in
        // provider metadata or silently dropping the requested boundary.
        if let Some(identity) = term
            .strip_prefix("source:")
            .or_else(|| term.strip_prefix("+source:"))
        {
            if identity.is_empty() || source.is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "Use at most one nonempty source:<canonical namespace> scope.".to_string(),
                ));
            }
            source = Some(identity.to_string());
        } else {
            terms.push(term);
        }
    }
    let query = normalize_tool_search_query(&terms.join(" "));
    if query.is_empty() {
        return Err(FunctionCallError::RespondToModel(
            if source.is_some() {
                "A source scope needs a capability term or exact tool name, using `capability source:<advertised-source>` from the current deferred catalog. In Code Mode, filter ALL_TOOL_NAMES locally to inspect names without a search. No search ran."
            } else {
                "query must not be empty"
            }.to_string(),
        ));
    }

    Ok(ToolSearchQueryKey {
        query,
        limit,
        source,
    })
}

fn tool_search_candidate_limit(effective_limit: usize, inventory_size: usize) -> usize {
    effective_limit
        .saturating_mul(TOOL_SEARCH_CANDIDATE_MULTIPLIER)
        .min(inventory_size)
}

