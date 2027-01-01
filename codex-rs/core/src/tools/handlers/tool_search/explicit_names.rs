//! Owns resolving tool names that a query spells out.

use std::collections::HashSet;

use bm25::Tokenizer;
use codex_tools::TOOL_SEARCH_DEFAULT_LIMIT;
use codex_tools::ToolName;

use crate::FunctionCallError;
use super::ToolSearchHandler;
use super::index::ToolSearchDocumentId;
use super::index::ToolSearchQueryTerms;
use super::index::ToolSearchTokenizer;
use super::index::matches_source;
use super::query::ToolSearchQueryKey;
use super::query::validate_tool_search_query;

fn ambiguous_tool_name_casing(alternatives: impl std::fmt::Display) -> String {
    format!(
        "Ambiguous case-folded tool identity; use exact casing: {alternatives}"
    )
}

impl ToolSearchHandler {
    pub(super) fn scoped_exact_documents<'a>(
        &'a self,
        term: &'a str,
        source: Option<&'a str>,
    ) -> impl Iterator<Item = ToolSearchDocumentId> + 'a {
        self.exact_name_index
            .get(term)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |id| matches_source(id.info(&self.search_infos), source))
    }

    // Both default limit selection and ambiguity reporting need the actual
    // matching callables, not the number of matching namespace documents.
    pub(super) fn scoped_exact_names<'a>(
        &'a self,
        term: &'a str,
        source: Option<&'a str>,
    ) -> impl Iterator<Item = ToolName> + 'a {
        self.scoped_exact_documents(term, source).flat_map(move |id| {
            let selected = id.name_index(&self.name_indexes).output_names_for(term);
            id.info(&self.search_infos)
                .entry
                .output
                .callable_tool_names()
                .into_iter()
                .filter(move |name| selected.is_some_and(|names| names.contains(&name.name)))
        })
    }

    fn identity_query_key(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<ToolSearchQueryKey, FunctionCallError> {
        let mut key = validate_tool_search_query(query, limit)?;
        if !self.exact_name_index.contains_key(&key.query) {
            let folded = key.query.to_lowercase();
            let alternatives = self.folded_name_index.get(&folded).into_iter().flatten()
                .filter(|name| self.scoped_exact_documents(name, key.source.as_deref()).next().is_some())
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
                    return Err(self.discovery_failure(
                        super::SearchReason::AmbiguousName,
                        ambiguous_tool_name_casing(alternatives.join(", ")),
                    ));
                }
            }
        }
        Ok(key)
    }

    pub(super) fn identity_query_terms(&self, query: &str) -> Vec<String> {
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

    pub(super) fn resolved_query_key(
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
            .scoped_exact_names(&key.query, key.source.as_deref())
            .collect::<HashSet<_>>();
        if names.len() == 1 {
            key.limit = 1;
        }
        Ok(key)
    }

    pub(super) fn is_identity_list(&self, query: &str, terms: &ToolSearchQueryTerms) -> bool {
        terms.source_qualifiers.is_empty()
            && query.split_whitespace().all(|term| {
                self.exact_name_index.contains_key(term)
                    || (term.contains('_') && !term.starts_with('+'))
            })
    }
}
