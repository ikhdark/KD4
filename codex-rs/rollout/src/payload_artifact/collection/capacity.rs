//! Owns the limits of an inventory with the cooldown after exceeding one.

use std::fmt;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

const FIRST_CAPACITY_RETRY: Duration = Duration::from_secs(24 * 60 * 60);

const MAX_CAPACITY_RETRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const MAX_DEFERRED_HOMES: usize = 16;

static CAPACITY_DEFERRALS: Mutex<Vec<CapacityDeferral>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CapacityLimit {
    Depth,
    Entries,
    PartitionKeys,
    DecodedBytes,
    CompressedBytes,
    RecordBytes,
}

#[derive(Debug)]
pub(super) struct InventoryCapacity {
    limit: CapacityLimit,
    at: PathBuf,
}

impl fmt::Display for InventoryCapacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.limit {
            CapacityLimit::Depth => "mark directory depth limit",
            CapacityLimit::Entries => "directory entry limit",
            CapacityLimit::PartitionKeys => "payload partition key limit",
            CapacityLimit::DecodedBytes => "decoded mark byte limit",
            CapacityLimit::CompressedBytes => "compressed mark byte limit",
            CapacityLimit::RecordBytes => "rollout record byte limit",
        };
        write!(
            f,
            "home payload inventory capacity exceeded: {reason} at {}; sweep skipped",
            self.at.display()
        )
    }
}

impl std::error::Error for InventoryCapacity {}

pub(super) fn capacity_error(limit: CapacityLimit, at: &Path) -> io::Error {
    io::Error::other(InventoryCapacity {
        limit,
        at: at.to_path_buf(),
    })
}

#[derive(Clone)]
pub(super) struct CapacityDeferral {
    home: PathBuf,
    limit: CapacityLimit,
    pub(super) retry_at: Instant,
    delay: Duration,
}

pub(super) fn capacity_deferral(home: &Path) -> Option<CapacityDeferral> {
    CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|deferred| deferred.home == home)
        .cloned()
}

pub(super) fn defer_capacity(home: &Path, limit: &InventoryCapacity, previous: Option<&CapacityDeferral>) {
    // Foreground publication (or another unrelated directory change) cannot
    // waive this cooldown. Inventory alone can establish safe reclamation.
    let delay = previous
        .filter(|previous| previous.limit == limit.limit)
        .map_or(FIRST_CAPACITY_RETRY, |previous| {
            (previous.delay * 2).min(MAX_CAPACITY_RETRY)
        });
    let deferred = CapacityDeferral {
        home: home.to_path_buf(),
        limit: limit.limit,
        retry_at: Instant::now() + delay,
        delay,
    };
    let mut entries = CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|previous| previous.home != home);
    if entries.len() == MAX_DEFERRED_HOMES {
        entries.remove(0);
    }
    entries.push(deferred);
}

pub(super) fn clear_capacity_deferral(home: &Path) {
    CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|deferred| deferred.home != home);
}
