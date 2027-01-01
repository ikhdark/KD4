//! Ordered row delivery within one query and its pinned source prefixes.

use codex_protocol::artifact::script_pages::serialized_len;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::references::References;
use super::{MIB, QUERY_OUTPUT_OVER_BUDGET, ROW_OUTPUT_OVER_BUDGET, Result, err};

pub(super) const STALE: &str =
    "Structured query continuation changed or no longer matches the query, ordered sources or pinned prefixes. Restart the query; do not combine populations.";

pub(super) fn digest(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value).map_err(err)?)))
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Totals {
    pub(super) scanned: usize,
    pub(super) matched: usize,
    pub(super) malformed: usize,
    #[serde(default, skip_serializing_if = "References::is_empty")]
    pub(super) references: References,
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Position {
    pub(super) source_index: usize,
    pub(super) byte_start: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    pub(super) population_sha256: String,
    pub(super) pinned_bytes: Vec<u64>,
    pub(super) totals: Totals,
    pub(super) row_start: usize,
    pub(super) next: Position,
}

// Detect edits to the resume position and totals. This is a consistency
// check, not authority: every page still reads and hashes all pinned bytes.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Continuation {
    cursor: Cursor,
    checksum: String,
}

impl Continuation {
    pub(super) fn validate(&self, sources: usize, limit: usize) -> Result<&Cursor> {
        let c = &self.cursor;
        if limit == 0 || c.pinned_bytes.len() != sources || c.next.source_index >= sources
            || c.row_start >= c.totals.matched || c.totals.matched > c.totals.scanned
            || self.checksum != digest(c)?
        {
            return Err(STALE.into());
        }
        Ok(c)
    }
}

#[derive(Default)]
pub(super) struct RowPage {
    rows: Vec<(Position, Value, usize)>,
    bytes: usize,
    next: Option<Position>,
}

impl RowPage {
    pub(super) fn full(&self) -> bool {
        self.next.is_some()
    }

    /// No further row can enter the page.
    pub(super) fn is_closed(&self, limit: usize) -> bool {
        limit == 0 || self.full()
    }

    pub(super) fn offer(&mut self, position: Position, event: &Value, limit: usize) -> Result<()> {
        if self.is_closed(limit) {
            return Ok(());
        }
        if self.rows.len() == limit {
            self.next = Some(position);
            return Ok(());
        }
        let bytes = serialized_len(event).map_err(err)? + usize::from(!self.rows.is_empty());
        if self.bytes + bytes > MIB {
            if self.rows.is_empty() {
                return Err(ROW_OUTPUT_OVER_BUDGET.into());
            }
            self.next = Some(position);
        } else {
            self.rows.push((position, event.clone(), bytes));
            self.bytes += bytes;
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        mut result: Value,
        prior: Option<&Cursor>,
        population_sha256: String,
        pinned_bytes: Vec<u64>,
        totals: Totals,
    ) -> Result<Value> {
        let start = prior.map_or(0, |c| c.row_start);
        let end = start.checked_add(self.rows.len()).ok_or(STALE)?;
        if let Some(c) = prior
            && (c.population_sha256 != population_sha256
                || self.rows.first().map(|r| r.0) != Some(c.next)
                || end > totals.matched || (end < totals.matched) != self.full())
        {
            return Err(STALE.into());
        }
        result["population_sha256"] = json!(population_sha256);
        result["row_start"] = json!(start);
        result["rows"] = json!([]);
        // Charge the actual envelope, including aggregates and continuation.
        // Never skip a large event in favor of a later, smaller one.
        loop {
            let count = self.rows.len();
            result["rows_omitted"] = json!(totals.matched - count);
            result["continuation"] = match self.next {
                None => Value::Null,
                Some(next) => {
                    let cursor = Cursor {
                        population_sha256: population_sha256.clone(),
                        pinned_bytes: pinned_bytes.clone(),
                        totals,
                        row_start: start + count,
                        next,
                    };
                    json!(Continuation { checksum: digest(&cursor)?, cursor })
                }
            };
            let envelope = serialized_len(&result).map_err(err)?;
            if envelope > MIB {
                return Err(format!("result over {} MiB. {QUERY_OUTPUT_OVER_BUDGET}", MIB >> 20));
            }
            if self.bytes <= MIB - envelope {
                break;
            }
            while self.bytes > MIB - envelope {
                let (position, _, bytes) = self.rows.pop().ok_or(ROW_OUTPUT_OVER_BUDGET)?;
                self.next = Some(position);
                self.bytes -= bytes;
            }
            // The first page may contain only aggregates. A row-only page
            // must always advance, even when an escaped scalar is enormous.
            if prior.is_some() && self.rows.is_empty() {
                return Err(ROW_OUTPUT_OVER_BUDGET.into());
            }
        }
        result["rows"] = Value::Array(self.rows.into_iter().map(|(_, row, _)| row).collect());
        Ok(result)
    }
}
