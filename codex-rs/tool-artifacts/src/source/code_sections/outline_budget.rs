//! Owns how many identity bytes one walk may materialize.

use crate::source::structural_metrics::Limit;

pub(in crate::source) const MAX_OUTLINE_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct OutlineBudget<'a> {
    remaining_outline_bytes: usize,
    /// Where the walk reports that this budget ended it.
    limit: Option<&'a mut Option<String>>,
}

impl<'a> OutlineBudget<'a> {
    pub(super) fn new(limit: Option<&'a mut Option<String>>) -> Self {
        Self { remaining_outline_bytes: MAX_OUTLINE_BYTES, limit }
    }

    /// Return None once the budget is spent, which ends the whole walk.
    pub(super) fn charge(&mut self, bytes: usize) -> Option<()> {
        self.remaining_outline_bytes = self.remaining_outline_bytes.checked_sub(bytes).or_else(|| {
            if let Some(slot) = self.limit.as_deref_mut() {
                *slot = Some(Limit::OutlineBytes.label().into());
            }
            None
        })?;
        Some(())
    }
}
