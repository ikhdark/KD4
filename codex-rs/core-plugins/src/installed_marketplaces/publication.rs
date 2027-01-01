//! Owns the locks that keep readers from seeing a half-published marketplace.

use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_plugin::validate_plugin_segment;

use super::marketplace_install_root;

const MARKETPLACE_PUBLICATION_READ_TIMEOUT: Duration = Duration::from_millis(250);
// One plugin that the user opened, not the sum over all roots of a listing.
const MARKETPLACE_PUBLICATION_DETAIL_TIMEOUT: Duration = Duration::from_secs(2);

const MARKETPLACE_PUBLICATION_READ_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Aggregate retry-sleep budget across the roots of a discovery request.
/// Uncontended roots remain readable after the budget is exhausted.
pub(crate) struct MarketplacePublicationReadBudget {
    remaining: Duration,
}

impl Default for MarketplacePublicationReadBudget {
    fn default() -> Self {
        Self {
            remaining: MARKETPLACE_PUBLICATION_READ_TIMEOUT,
        }
    }
}

/// Stable same-marketplace operation lease. Acquire before config locking and
/// retain through filesystem publication, config update, and any rollback.
/// Reuse the entry-lock owner and its bounded wait; unrelated names do not wait.
pub(crate) fn lock_marketplace_operation(codex_home: &Path, name: &str) -> std::io::Result<std::fs::File> {
    validate_plugin_segment(name, "marketplace name").map_err(std::io::Error::other)?;
    crate::store::lock_plugin_cache_entry(&marketplace_install_root(codex_home).join(name))
}

/// Another process holds the operation lease, or its file cannot be opened.
pub(crate) fn marketplace_operation_unavailable(err: io::Error) -> String {
    format!("marketplace operation is busy or unavailable: {err}")
}

pub(crate) fn marketplace_publication_not_locked(err: io::Error) -> String {
    format!("failed to lock marketplace publication: {err}")
}

fn publication_fence_not_opened(err: io::Error) -> String {
    format!("failed to open marketplace publication fence: {err}")
}

fn publication_lock_path(install_root: &Path, name: &str) -> PathBuf {
    install_root.join(format!(".marketplace-publication-{name}"))
}

fn open_or_create_marketplace_publication(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Separate from the operation lease. Writers acquire that lease first and
/// never unlink the publication lock. Listing only opens an existing file.
pub(crate) fn lock_marketplace_publication(
    install_root: &Path,
    name: &str,
) -> io::Result<File> {
    let file = open_or_create_marketplace_publication(&publication_lock_path(install_root, name))?;
    file.lock()?;
    Ok(file)
}

/// Retain a shared lease across a detail read that cannot be replayed by the
/// listing reader. Create the stable fence if this is the first use of it.
pub(crate) fn lock_marketplace_publication_for_detail(
    codex_home: &Path,
    name: &str,
) -> Result<File, String> {
    validate_plugin_segment(name, "marketplace name")?;
    let install_root = marketplace_install_root(codex_home);
    let path = publication_lock_path(&install_root, name);
    let file = File::open(&path)
        .or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
            std::fs::create_dir_all(&install_root)?;
            open_or_create_marketplace_publication(&path)
        })
        .map_err(publication_fence_not_opened)?;
    lock_marketplace_publication_shared(file, &mut MarketplacePublicationReadBudget {
        remaining: MARKETPLACE_PUBLICATION_DETAIL_TIMEOUT,
    })
}

fn read_marketplace_publication(
    install_root: &Path,
    name: &str,
    budget: &mut MarketplacePublicationReadBudget,
) -> Result<Option<File>, String> {
    let file = match File::open(publication_lock_path(install_root, name)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(publication_fence_not_opened(err)),
    };
    lock_marketplace_publication_shared(file, budget).map(Some)
}

fn lock_marketplace_publication_shared(
    file: File,
    budget: &mut MarketplacePublicationReadBudget,
) -> Result<File, String> {
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if budget.remaining.is_zero() {
                    break;
                }
                let started = Instant::now();
                std::thread::sleep(
                    budget.remaining.min(MARKETPLACE_PUBLICATION_READ_POLL_INTERVAL),
                );
                budget.remaining = budget.remaining.saturating_sub(started.elapsed());
                if budget.remaining.is_zero() {
                    break;
                }
            }
            Err(err) => {
                return Err(format!(
                    "failed to lock marketplace publication fence: {}",
                    io::Error::from(err)
                ));
            }
        }
    }
    Err("timed out waiting for an update of the marketplace to finish".to_string())
}

pub(crate) fn with_marketplace_publication_read<T>(
    install_root: &Path,
    name: &str,
    budget: &mut MarketplacePublicationReadBudget,
    read: impl Fn() -> T,
) -> Result<T, String> {
    let lease = read_marketplace_publication(install_root, name, budget)?;
    let result = read();
    // A checkout has no lock file before its first publication. A first writer
    // must create it before mutating the checkout. If it appeared while we were reading,
    // discard the provisional result and repeat all probes under its lease.
    if lease.is_none()
        && let Some(_lease) = read_marketplace_publication(install_root, name, budget)?
    {
        return Ok(read());
    }
    Ok(result)
}
