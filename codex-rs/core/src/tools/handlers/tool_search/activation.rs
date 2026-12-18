use crate::FunctionCallError;
use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use std::collections::HashSet;

use super::MAX_TOOL_SEARCH_RESULT_BYTES;
use super::MIN_TOOL_ACTIVATION_RELEVANCE;
use super::ToolSearchHandler;
use super::ToolSearchResult;
use super::index::ToolSearchDocumentId;
use super::index::ToolSearchQueryTerms;
use super::result_budget::ToolSearchResultBuilder;
use super::result_budget::compact_exact_match_recovery;
use super::result_budget::loadable_tool_names;
use super::result_budget::serialize_loadable_tools;

impl ToolSearchHandler {
    pub(super) fn search_output_tools(
        &self,
        results: impl IntoIterator<Item = ToolSearchDocumentId>,
        exact_query: Option<&str>,
        query: &ToolSearchQueryTerms,
        limit: usize,
        source: Option<&str>,
    ) -> Result<ToolSearchResult, FunctionCallError> {
        let mut retained = ToolSearchResultBuilder::new();
        let mut activation_tools = Vec::new();
        let mut supplemental_tools = Vec::new();
        let mut unactivated_matches = Vec::new();
        let mut unactivated_bytes = 0;
        let mut omitted_result_count = 0usize;
        let mut enumeration_complete = true;
        let mut selected = HashSet::new();
        let identity_terms = exact_query
            .map(|query| self.identity_query_terms(query))
            .unwrap_or_default();
        let evidence = self
            .search_index
            .query_evidence(query, &self.search_infos, source);
        let mut results = results.into_iter().peekable();
        'results: while let Some(result_id) = results.next() {
            let result = &result_id.info(&self.search_infos).entry;
            let exact_match = exact_query.is_none_or(|raw_query| {
                let identity_list = query.source_qualifiers.is_empty()
                    && raw_query.split_whitespace().all(|term| {
                        self.exact_name_index.contains_key(term)
                            || (term.contains('_') && !term.starts_with('+'))
                    });
                std::iter::once(raw_query)
                    .chain(raw_query.split_whitespace().filter(|_| identity_list))
                    .chain(identity_terms.iter().map(String::as_str).filter(|_| identity_list))
                    .any(|term| {
                        self.exact_name_index
                            .get(term)
                            .is_some_and(|ids| ids.contains(&result_id))
                    })
            });
            if !exact_match
                && self.search_index.relevance(&evidence, result_id) < MIN_TOOL_ACTIVATION_RELEVANCE
            {
                for name in loadable_tool_names(result.output.as_ref()) {
                    let name = name.to_string();
                    let bytes = serde_json::to_vec(&name)
                        .map_err(|error| FunctionCallError::Fatal(error.to_string()))?
                        .len()
                        + 1;
                    if unactivated_matches.len() < limit
                        && unactivated_bytes + bytes <= MAX_TOOL_SEARCH_RESULT_BYTES / 4
                        && !unactivated_matches.contains(&name)
                    {
                        unactivated_bytes += bytes;
                        unactivated_matches.push(name);
                    }
                }
                continue;
            }
            let exact_output_names = exact_query.and_then(|query| {
                if let Some(names) = result_id
                    .name_index(&self.name_indexes)
                    .output_names_for(query)
                {
                    return Some(names.clone());
                }
                let names = std::iter::once(query)
                    .chain(query.split_whitespace())
                    .chain(identity_terms.iter().map(String::as_str))
                    .filter_map(|term| {
                        result_id
                            .name_index(&self.name_indexes)
                            .output_names_for(term)
                    })
                    .flatten()
                    .cloned()
                    .collect::<HashSet<_>>();
                (!names.is_empty()).then_some(names)
            });
            // Select callable identities before charging the receipt budget.
            // A namespace is a container, not one callable.
            let candidates: Box<dyn Iterator<Item = LoadableToolSpec> + '_> = match result
                .output
                .as_ref()
            {
                LoadableToolSpec::Function(_) => {
                    Box::new(std::iter::once_with(|| result.output.as_ref().clone()))
                }
                LoadableToolSpec::Namespace(namespace) => {
                    let remaining = limit.saturating_sub(selected.len());
                    let selected_members = namespace.tools.iter().enumerate()
                        .filter_map(|(index, member)| {
                            let ResponsesApiNamespaceTool::Function(member) = member;
                            selected.contains(&ToolName::namespaced(namespace.name.clone(), member.name.clone()))
                                .then_some(index)
                        }).collect::<HashSet<_>>();
                    let indexed = self.namespace_member_indexes.get(&result_id);
                    let order = if let Some((members, index)) =
                        indexed.filter(|_| exact_query.is_some() && exact_output_names.is_none())
                    {
                        // Rank callable descriptions before applying the callable
                        // limit. Share the authoritative output Arc; do not clone
                        // every schema merely to build ranking documents.
                        let ranked = index.top_matches(
                            query,
                            remaining.saturating_add(1),
                            members,
                            source.map(|_| namespace.name.as_str()),
                            &[],
                            |id| !selected_members.contains(&id.0),
                        ).0;
                        ranked.into_iter().map(|id| id.0).collect::<Vec<_>>()
                    } else {
                        let member_evidence = indexed
                            .filter(|_| !exact_match)
                            .map(|(members, index)| index.query_evidence(query, members, None));
                        let eligible = (0..namespace.tools.len()).filter(|member| {
                            let ResponsesApiNamespaceTool::Function(tool) = &namespace.tools[*member];
                            !selected_members.contains(member)
                                && exact_output_names.as_ref().is_none_or(|names| names.contains(&tool.name))
                                && indexed.is_none_or(|(_, index)| {
                                    let id = ToolSearchDocumentId(*member);
                                    index.matches_required_callables(query, id)
                                        && member_evidence.as_ref().is_none_or(|evidence| {
                                            index.relevance(evidence, id) >= MIN_TOOL_ACTIVATION_RELEVANCE
                                        })
                                })
                        });
                        eligible.take(remaining.saturating_add(1)).collect()
                    };
                    Box::new(
                        order
                            .into_iter()
                            .map(|index| &namespace.tools[index])
                            .filter(move |tool| {
                                let ResponsesApiNamespaceTool::Function(tool) = tool;
                                exact_output_names
                                    .as_ref()
                                    .is_none_or(|names| names.contains(&tool.name))
                            })
                            .map(|tool| {
                                LoadableToolSpec::Namespace(ResponsesApiNamespace {
                                    name: namespace.name.clone(),
                                    description: namespace.description.clone(),
                                    tools: vec![tool.clone()],
                                })
                            }),
                    )
                }
            };
            let mut candidates = candidates.peekable();
            while let Some(candidate) = candidates.next() {
                let names = loadable_tool_names(&candidate);
                if names.iter().all(|name| selected.contains(name)) {
                    continue;
                }
                selected.extend(names.iter().cloned());
                activation_tools.extend(names.iter().cloned());
                let candidate = result.normalize_output(candidate);
                if !retained.try_push(&candidate) {
                    supplemental_tools.extend(names);
                    let recovery = match &candidate {
                        // Flat recovery retains the complete serialized call
                        // contract and adds prose, so it cannot fit after this
                        // same candidate exhausted the unchanged byte budget.
                        LoadableToolSpec::Function(_) => None,
                        LoadableToolSpec::Namespace(namespace) => {
                            let local_names = namespace.tools.iter().map(|tool| {
                                let ResponsesApiNamespaceTool::Function(tool) = tool;
                                tool.name.clone()
                            }).collect();
                            compact_exact_match_recovery(&candidate, &local_names)
                        }
                    };
                    if !recovery.is_some_and(|recovery| retained.try_push(&recovery))
                    {
                        // The incomplete receipt reports omitted definitions;
                        // the next request advertises the authoritative contract.
                        omitted_result_count += 1;
                    }
                }
                if selected.len() == limit {
                    enumeration_complete = candidates.peek().is_none() && results.peek().is_none();
                    break 'results;
                }
            }
        }
        let (tools, encoded_tools_len) = retained.finish();
        activation_tools.extend(tools.iter().flat_map(loadable_tool_names));
        activation_tools.sort_unstable();
        activation_tools.dedup();
        let serialized_tools = serialize_loadable_tools(&tools);
        Ok(ToolSearchResult {
            enumeration_complete,
            tools,
            serialized_tools,
            activation_tools,
            supplemental_tools,
            unactivated_matches,
            unmatched_identifiers: Vec::new(),
            omitted_result_count,
            encoded_tools_len,
            exact_name_ambiguity: None,
        })
    }
}
