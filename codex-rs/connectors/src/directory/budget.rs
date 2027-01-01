//! One budget for both public and workspace pages of a connector listing.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

// Use the remote plugin catalog's supported page and aggregate body sizes.
// The 128 MiB disk allowance covers a different, normalized representation.
pub(super) const LISTING_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const LISTING_TIMED_OUT: &str = "connector directory listing timed out";
const MAX_PAGES: usize = 100;
const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LISTING_BYTES: usize = 64 * 1024 * 1024;
const LISTING_TOO_LARGE: &str = "connector directory exceeded its total response byte limit";

pub struct DirectoryPageBudget {
    pub deadline: Instant,
    page_remaining: usize,
    listing_remaining: Arc<AtomicUsize>,
}

impl DirectoryPageBudget {
    /// Charge decoded bytes before appending them, including unknown or hidden metadata.
    pub fn consume(&mut self, bytes: usize) -> anyhow::Result<()> {
        anyhow::ensure!(
            bytes <= self.page_remaining,
            "connector directory page exceeded {MAX_PAGE_BYTES} response bytes"
        );
        self.listing_remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(bytes))
            .map_err(|_| anyhow::anyhow!(LISTING_TOO_LARGE))?;
        self.page_remaining -= bytes;
        Ok(())
    }
}

// Page construction is serialized by the pager; response chunks can interleave.
pub(super) fn page_budgets(deadline: Instant) -> impl FnMut() -> anyhow::Result<DirectoryPageBudget> {
    let mut remaining = MAX_PAGES;
    let listing_remaining = Arc::new(AtomicUsize::new(MAX_LISTING_BYTES));
    move || {
        anyhow::ensure!(Instant::now() < deadline, LISTING_TIMED_OUT);
        anyhow::ensure!(remaining > 0, "connector directory exceeded {MAX_PAGES} pages");
        anyhow::ensure!(listing_remaining.load(Ordering::Relaxed) > 0, LISTING_TOO_LARGE);
        remaining -= 1;
        Ok(DirectoryPageBudget {
            deadline,
            page_remaining: MAX_PAGE_BYTES,
            listing_remaining: Arc::clone(&listing_remaining),
        })
    }
}
