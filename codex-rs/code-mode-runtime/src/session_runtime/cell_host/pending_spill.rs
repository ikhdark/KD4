//! Owns byte accounting of a terminal event that is being spilled.

use std::sync::Arc;

use super::super::CellId;
use super::super::Inner;
use super::super::SessionRuntimeDelegate;
use super::super::terminal::CachedCellEvent;
use super::super::terminal::retire_spill;

pub(super) const TERMINAL_SPILL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

// Owns the byte-accounting transition even if the close hook unwinds while
// calling its delegate. It never publishes over a newer receipt.
pub(super) struct PendingTerminalSpill<'a, D: SessionRuntimeDelegate> {
    pub(super) inner: &'a Inner<D>,
    pub(super) cell_id: &'a CellId,
    pub(super) inline: Arc<CachedCellEvent>,
    pub(super) bytes: usize,
    pub(super) settled: bool,
}

impl<D: SessionRuntimeDelegate> PendingTerminalSpill<'_, D> {
    pub(super) fn finish(&mut self, replacement: (Arc<CachedCellEvent>, usize)) {
        let mut retired_spills = Vec::new();
        {
            let mut cache = self.inner.terminal_cells.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.entry(self.cell_id).is_some_and(|entry| Arc::ptr_eq(&entry, &self.inline)) {
                cache.insert_cached(self.cell_id.clone(), replacement, &mut retired_spills);
            } else {
                retire_spill(replacement.0, &mut retired_spills);
            }
        }
        self.settled = true;
        self.inner.spawn_spill_cleanup(retired_spills);
    }
}

impl<D: SessionRuntimeDelegate> Drop for PendingTerminalSpill<'_, D> {
    fn drop(&mut self) {
        if !self.settled {
            self.finish((Arc::clone(&self.inline), self.bytes));
        }
    }
}
