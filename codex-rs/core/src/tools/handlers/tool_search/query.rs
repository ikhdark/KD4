//! Owns which tool_search queries are accepted.

use crate::FunctionCallError;

const ONE_SOURCE_SCOPE: &str = "Use at most one nonempty source:<canonical namespace> scope.";
const SOURCE_SCOPE_NEEDS_TERM: &str =
    "A source scope needs a capability term or exact tool name, using `capability source:<advertised-source>` from the current deferred catalog. In Code Mode, filter ALL_TOOL_NAMES locally to inspect names without a search. No search ran.";
const MAX_TOOL_SEARCH_QUERY_BYTES: usize = 4 * 1024;

pub(super) const MAX_TOOL_SEARCH_LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToolSearchQueryKey {
    pub(super) query: String,
    pub(super) limit: usize,
    pub(super) source: Option<String>,
}

pub(super) fn normalize_tool_search_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn validate_tool_search_query(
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
                return Err(FunctionCallError::RespondToModel(ONE_SOURCE_SCOPE.to_string()));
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
                SOURCE_SCOPE_NEEDS_TERM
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
