//! Charge the actually projected text once per packet, not the sum of
//! nested reads and the packet that displayed their reduction.
use std::collections::BTreeMap;

const PROJECTIONS_ARE_BOUNDED: &str =
    "Default high-volume projections are bounded; use retained output or an explicit budget for required detail.";

#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq)]
pub enum PacketKind {
    Read,
    Command,
    Recovery,
    Mixed,
    Cell,
}

impl PacketKind {
    pub fn classify(recovery: bool, commands: bool, reads: bool) -> Self {
        match (recovery, commands, reads) {
            (true, _, _) => Self::Recovery,
            (false, true, true) => Self::Mixed,
            (false, false, true) => Self::Read,
            (false, true, false) => Self::Command,
            (false, false, false) => Self::Cell,
        }
    }
}

#[derive(Default, Debug)]
pub(super) struct Projection {
    current: BTreeMap<PacketKind, usize>,
    refill: BTreeMap<PacketKind, usize>,
}

impl Projection {
    pub(super) fn observe(&mut self, kind: PacketKind, bytes: usize) {
        if bytes > 0 {
            let value = self.current.entry(kind).or_default();
            *value = value.saturating_add(bytes);
        }
    }

    pub(super) fn rotate(&mut self, rapid: bool) {
        self.refill = std::mem::take(&mut self.current);
        if !rapid {
            self.refill.clear();
        }
    }

    pub(super) fn limit(&self, kind: PacketKind, normal: usize) -> usize {
        // Do not shrink explicit budgets, live ownership, failed deliveries
        // or recovery reads. Bound only the dominant default projection.
        if kind != PacketKind::Recovery
            && self.refill.contains_key(&kind)
            && self.refill.get(&kind) == self.refill.values().max()
        {
            normal.div_ceil(2)
        } else {
            normal
        }
    }

    pub(super) fn summary(&self) -> Option<String> {
        (!self.refill.is_empty()).then(||format!(
            "Projected Code Mode text bytes since the previous compaction (not total context): {:?}. {PROJECTIONS_ARE_BOUNDED}", self.refill))
    }
}
