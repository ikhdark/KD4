//! Owns the limits a query must satisfy before it runs.

use std::collections::BTreeSet;

use super::Query;
use super::Result;
use super::predicate::Patterns;
use super::projection::Expression;
use super::projection::Scalar;

/// A query that passed its limits, with every pointer it needs from a row.
pub(super) struct QueryPlan<'q> {
    pub(super) paths: BTreeSet<String>,
    pub(super) patterns: Patterns,
    pub(super) by: &'q [String],
    pub(super) measures: &'q [String],
    pub(super) limit: usize,
}

const MAX_PREFIX_CHARS: usize = 8192;
const MAX_POINTER_DEPTH: usize = 32;
const MAX_SELECT_ALIASES: usize = 32;
const MAX_POINTERS: usize = 96;
const MAX_TOP_K: usize = 100;
const OTHER_POINTER_USE: &str =
    "Only num_sub and coalesce require an other pointer; omit it for other projections";
const ALIASES_NOT_POINTERS: &str =
    "group_by, measures and top_k.field must name select aliases, not pointers";
const MEASURES_MUST_BE_DISTINCT: &str = "measures must contain distinct select aliases";

fn row_limit_range() -> String {
    format!("limit must be 0..={}; filter rows or use group_by for counts", Query::MAX_ROW_LIMIT)
}

impl Query {
    pub(super) fn plan(&self) -> Result<QueryPlan<'_>> {
        let mut paths = BTreeSet::new();
        let mut patterns = Patterns::new();
        if let Some(p) = &self.filter {
            p.prepare(&mut paths, &mut patterns)?;
        }
        for expr in self.select.values() {
            match expr {
                Expression::Pointer(p) => {
                    paths.insert(p.clone());
                }
                Expression::Derived {
                    op,
                    pointer,
                    other,
                    n,
                } => {
                    if matches!(op, Scalar::NumSub | Scalar::Coalesce) != other.is_some() {
                        return Err(OTHER_POINTER_USE.into());
                    }
                    if n.is_some_and(|n| n > MAX_PREFIX_CHARS) {
                        return Err(format!("prefix n must be at most {MAX_PREFIX_CHARS} characters"));
                    }
                    paths.insert(pointer.clone());
                    paths.extend(other.clone());
                }
            }
        }
        paths.extend(self.correlate_by.clone());
        let by = self.group_by.as_deref().unwrap_or_default();
        let measures = self.measures.as_deref().unwrap_or_default();
        let limit = self.limit.unwrap_or(Self::DEFAULT_ROW_LIMIT);
        if paths
            .iter()
            .any(|p| !crate::structured::valid_pointer(p) || p.matches('/').count() > MAX_POINTER_DEPTH)
        {
            return Err(format!("Use RFC 6901 pointers up to {MAX_POINTER_DEPTH} levels deep; escape ~ as ~0 and / as ~1 in keys"));
        }
        if self.select.len() > MAX_SELECT_ALIASES || paths.len() > MAX_POINTERS {
            return Err(format!("Use at most {MAX_SELECT_ALIASES} select aliases and {MAX_POINTERS} distinct query pointers"));
        }
        if limit > Self::MAX_ROW_LIMIT {
            return Err(row_limit_range());
        }
        if self.top_k.as_ref().is_some_and(|t| t.k == 0 || t.k > MAX_TOP_K) {
            return Err(format!("top_k.k must be 1..={MAX_TOP_K}"));
        }
        if by.iter()
            .chain(measures)
            .chain(self.top_k.iter().map(|t| &t.field))
            .any(|s| !self.select.contains_key(s))
        {
            return Err(ALIASES_NOT_POINTERS.into());
        }
        if measures.iter().collect::<BTreeSet<_>>().len() != measures.len() {
            return Err(MEASURES_MUST_BE_DISTINCT.into());
        }
        Ok(QueryPlan { paths, patterns, by, measures, limit })
    }
}
