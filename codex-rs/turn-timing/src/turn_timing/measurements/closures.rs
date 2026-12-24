//! Bounded owner endpoints. A repeated identity taints that key, even
//! after retention has filled. Other retained keys remain independently usable.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::LIMIT;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Closures {
    rows: BTreeMap<String, Value>,
    actual: u64,
    duplicates: u64,
    dropped: u64,
}

impl Closures {
    pub(super) fn record(&mut self, key: String, row: Value) {
        self.actual = self.actual.saturating_add(1);
        if let Some(previous) = self.rows.get_mut(&key) {
            previous["ambiguous"] = json!(true);
            self.duplicates = self.duplicates.saturating_add(1);
        } else if self.rows.len() >= LIMIT {
            self.dropped = self.dropped.saturating_add(1);
        } else {
            self.rows.insert(key, row);
        }
    }

    pub(super) fn snapshot<'a, T: serde::Serialize>(&'a self, project: impl Fn(&'a Value) -> T) -> Value {
        json!({
            "schemaVersion": 1,
            "complete": self.actual == self.rows.len() as u64,
            "actualCount": self.actual,
            "duplicateCount": self.duplicates,
            "droppedCount": self.dropped,
            "rows": self.rows.values().map(project).collect::<Vec<_>>(),
        })
    }
}
