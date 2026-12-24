//! Native threshold and packet-fit decisions. No prompt or output content.
//! A hit records a comparison, not successful compaction, delivery or recovery.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, json};

use super::{LIMIT, TurnTimingState};

/// Unavailable or inapplicable measurements stay null. Packet demand and
/// consumption are measured in text bytes separately, never guessed in tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetDecision {
    pub owner: &'static str,
    pub budget_id: &'static str,
    pub kind: &'static str,
    pub unit: &'static str,
    pub boundary: &'static str,
    #[serde(rename = "default")]
    pub default_limit: Option<i64>,
    pub configured: Option<i64>,
    pub effective: Option<i64>,
    pub hard_limit: Option<i64>,
    pub requested: Option<usize>,
    pub demand: Option<i64>,
    pub consumed: Option<i64>,
    pub reserve: Option<i64>,
    pub hit: Option<bool>,
    pub truncated: Option<bool>,
    pub omitted: Option<usize>,
    pub omitted_unit: Option<&'static str>,
    pub recovery: Option<bool>,
    pub demand_bytes: Option<usize>,
    pub consumed_bytes: Option<usize>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    #[serde(flatten)]
    decision: BudgetDecision,
    sequence: u64,
    remaining: Option<i64>,
    operation_id: Option<String>,
    model: Option<String>,
    context_window: Option<i64>,
    at_ns: Option<u64>,
    after_request_id: Option<String>,
}

// The detail prefix carries order and request attribution. Totals cover
// later decisions too, without treating an unavailable comparison as a miss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
struct Outcome {
    owner: &'static str,
    budget_id: &'static str,
    kind: &'static str,
    unit: &'static str,
    boundary: &'static str,
    hit: Option<bool>,
    truncated: Option<bool>,
    recovery: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Counts {
    count: u64,
    overflow_count: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Inventory {
    actual: u64,
    rows: Vec<Arc<Observation>>,
    totals: BTreeMap<Outcome, Counts>,
    unaggregated: u64,
}

impl Inventory {
    fn count(&mut self, decision: BudgetDecision) {
        self.actual = self.actual.saturating_add(1);
        let BudgetDecision { owner, budget_id, kind, unit, boundary, hit, truncated, recovery, .. } = decision;
        let key = Outcome { owner, budget_id, kind, unit, boundary, hit, truncated, recovery };
        if self.totals.len() >= LIMIT && !self.totals.contains_key(&key) {
            self.unaggregated = self.unaggregated.saturating_add(1);
            return;
        }
        let counts = self.totals.entry(key).or_default();
        counts.count = counts.count.saturating_add(1);
        if self.rows.len() >= LIMIT {
            counts.overflow_count = counts.overflow_count.saturating_add(1);
        }
    }

    pub(super) fn snapshot(&self) -> Value {
        let totals = self.totals.iter().map(|(key, counts)| {
            let mut row = json!(key);
            row["count"] = json!(counts.count);
            row["overflowCount"] = json!(counts.overflow_count);
            row
        }).collect::<Vec<_>>();
        json!({
            "schemaVersion": 1,
            "scope": "context thresholds, worker compactions, structured query row projections and code-mode packet fits before terminal freeze",
            "actualCount": self.actual,
            "complete": self.actual == self.rows.len() as u64,
            "overflowCount": self.actual.saturating_sub(self.rows.len() as u64),
            "totalsComplete": self.unaggregated == 0 && self.actual != u64::MAX,
            "unaggregatedCount": self.unaggregated,
            "totals": totals,
            "rows": self.rows.iter().map(Arc::as_ref).collect::<Vec<_>>(),
        })
    }
}

fn identifier(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 256).then(|| value.to_owned())
}

impl BudgetDecision {
    /// A completed query counts all matches even in summary-only mode.
    /// This measures row projection, not missing input or demand for a retry.
    pub fn structured_rows(requested: Option<usize>, result: &Value) -> Option<Self> {
        use codex_tool_artifacts::structured_query::Query;
        let matched = result["matched"].as_i64()?;
        let shown = result["rows"].as_array()?.len();
        let omitted = result["rows_omitted"].as_u64()?;
        if (shown as u64).checked_add(omitted)? != u64::try_from(matched).ok()? {
            return None;
        }
        Some(Self {
            owner: "tools.structured_query",
            budget_id: "row_projection",
            kind: "hard",
            unit: "rows",
            boundary: if requested == Some(0) { "summary_only" } else { "selected_rows" },
            default_limit: Some(Query::DEFAULT_ROW_LIMIT as i64),
            requested,
            effective: Some(requested.unwrap_or(Query::DEFAULT_ROW_LIMIT) as i64),
            hard_limit: Some(Query::MAX_ROW_LIMIT as i64),
            demand: Some(matched),
            consumed: Some(shown as i64),
            hit: Some(omitted > 0),
            truncated: Some(omitted > 0),
            omitted: Some(usize::try_from(omitted).ok()?),
            omitted_unit: Some("rows"),
            ..Self::default()
        })
    }
}

impl TurnTimingState {
    /// Compare paired limits at one clock reading. Preserve the first LIMIT
    /// observations and keep counting after detail retention fills.
    pub fn record_budget_decisions(
        &self,
        model: &str,
        context_window: Option<i64>,
        operation_id: Option<&str>,
        decisions: &[BudgetDecision],
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let at = state.event_offset_ns(self.clock.sample().time.monotonic_ns);
        let after_request_id = at.and_then(|at| state.preceding_request_id(at)).and_then(identifier);
        let capture = &mut state.measurements;
        capture.enabled = true;
        let inventory = &mut capture.budgets;
        for &decision in decisions {
            inventory.count(decision);
            if inventory.rows.len() >= LIMIT {
                continue;
            }
            inventory.rows.push(Arc::new(Observation {
                decision,
                sequence: inventory.actual,
                remaining: decision.effective.zip(decision.demand)
                    .map(|(limit, demand)| limit.saturating_sub(demand).max(0)),
                operation_id: operation_id.and_then(identifier),
                model: identifier(model),
                context_window,
                at_ns: at.and_then(|ns| u64::try_from(ns).ok()),
                after_request_id: after_request_id.clone(),
            }));
        }
    }
}
