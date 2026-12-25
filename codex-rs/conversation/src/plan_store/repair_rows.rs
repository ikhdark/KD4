//! Owns the byte-capped row list that plan errors embed.

use serde::Serialize;

/// An individual error section is capped by serialized bytes. Exact identities
/// are never truncated; the enclosing view gives counts for omitted rows.
#[derive(Serialize)]
pub(super) struct PlanRepairRows {
    pub(super) rows: Vec<serde_json::Value>,
    #[serde(skip)]
    remaining: usize,
    pub(super) omitted: usize,
}

impl Default for PlanRepairRows {
    fn default() -> Self {
        // Rows cost their payload plus a separator; reserve the final bracket.
        Self { rows: Vec::new(), remaining: 4095, omitted: 0 }
    }
}

impl PlanRepairRows {
    pub(super) fn push_lazy(&mut self, row: impl FnOnce() -> serde_json::Value) {
        if self.rows.len() == 24 {
            self.omitted += 1;
        } else {
            self.push(row());
        }
    }

    pub(super) fn push(&mut self, row: serde_json::Value) {
        if self.rows.len() < 24
            && let Some(remaining) = self.remaining.checked_sub(row.to_string().len() + 1)
        {
            self.rows.push(row);
            self.remaining = remaining;
        } else {
            self.omitted += 1;
        }
    }
}

pub fn quoted_step(step: &str) -> String {
    const MAX_CHARS: usize = 80;
    let mut text = step.chars().take(MAX_CHARS).collect::<String>();
    if step.chars().nth(MAX_CHARS).is_some() {
        text.push_str("...");
    }
    format!("{text:?}")
}
