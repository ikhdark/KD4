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
                        return Err("Only num_sub and coalesce require an other pointer; omit it for other projections".into());
                    }
                    if n.is_some_and(|n| n > 8192) {
                        return Err("prefix n must be at most 8192 characters".into());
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
            .any(|p| !crate::structured::valid_pointer(p) || p.matches('/').count() > 32)
        {
            return Err("Use RFC 6901 pointers up to 32 levels deep; escape ~ as ~0 and / as ~1 in keys".into());
        }
        if self.select.len() > 32 || paths.len() > 96 {
            return Err("Use at most 32 select aliases and 96 distinct query pointers".into());
        }
        if limit > Self::MAX_ROW_LIMIT {
            return Err(format!("limit must be 0..={}; filter rows or use group_by for counts", Self::MAX_ROW_LIMIT));
        }
        if self.top_k.as_ref().is_some_and(|t| t.k == 0 || t.k > 100) {
            return Err("top_k.k must be 1..=100".into());
        }
        if by.iter()
            .chain(measures)
            .chain(self.top_k.iter().map(|t| &t.field))
            .any(|s| !self.select.contains_key(s))
        {
            return Err("group_by, measures and top_k.field must name select aliases, not pointers".into());
        }
        if measures.iter().collect::<BTreeSet<_>>().len() != measures.len() {
            return Err("measures must contain distinct select aliases".into());
        }
        Ok(QueryPlan { paths, patterns, by, measures, limit })
    }
}
