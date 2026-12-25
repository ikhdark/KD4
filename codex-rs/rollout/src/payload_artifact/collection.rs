//! Explicit cutover: only cooperating publishers and home-local recovery sources.
use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod capacity;
mod home_bookkeeping;
mod inventory;
mod records;

use inventory::{Inventory, Key, Keys};
use capacity::CapacityLimit;
use capacity::InventoryCapacity;
use capacity::capacity_deferral;
use capacity::capacity_error;
use capacity::clear_capacity_deferral;
use capacity::defer_capacity;
use home_bookkeeping::is_home_bookkeeping;
use home_bookkeeping::is_home_database_file;

const ALIASED_PAYLOAD_STORE: &str = "aliased payload store";

// Limit source traversal separately from the partitioned content-addressed pool.
// If either inventory is incomplete, leave all payloads untouched.
const MAX_INVENTORY_ENTRIES: usize = 1_000_000;
const MAX_MARK_DEPTH: usize = 64;
const MAX_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_COMPRESSED_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;

const POLICY_FILE: &str = "archive-retention.policy";

pub fn home_retention_enabled(home: &Path) -> bool {
    let path = home.join(POLICY_FILE);
    let expected = b"local-home-only:7-days\n";
    fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
        && fs::read(path).is_ok_and(|bytes| bytes == expected)
}

pub async fn collect_home_payloads(home: &Path) -> io::Result<usize> {
    let home = home.to_path_buf();
    let Some((home, dir, owner, signal)) = tokio::task::spawn_blocking(move || {
        if !home_retention_enabled(&home) {
            return Ok::<_, io::Error>(None);
        }
        let home = fs::canonicalize(home)?;
        // A deferred inventory need not take the move owner or scan staging.
        if capacity_deferral(&home)
            .is_some_and(|deferred| Instant::now() < deferred.retry_at)
        {
            return Ok(None);
        }
        let dir = home.join(super::PAYLOAD_DIRECTORY);
        if !dir.try_exists()? {
            return Ok(None);
        }
        direct(&dir)?;
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".retention.lock"))?;
        // Reset only while no sweep can be active and before we hold moves:
        // every signal raised against this pass must reach its first poll.
        match owner.try_lock_shared() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let signal = dir.join(super::YIELD_SIGNAL);
        match fs::remove_file(&signal) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }
        owner.unlock()?;
        match owner.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        Ok(Some((home, dir, owner, signal)))
    })
    .await
    .map_err(io::Error::other)??
    else {
        return Ok(0);
    };
    let Some(moves) = crate::try_lock_rollout_moves(&home).await? else {
        return Ok(0);
    };
    if crate::has_recoverable_delete_staging(&home).await? {
        return Ok(0);
    }
    tokio::task::spawn_blocking(move || {
        let _moves = moves;
        let _owner = owner;
        direct(&dir)?;
        // Another pass may have recorded a deferral before we took the owner.
        let previous = capacity_deferral(&home);
        if previous.as_ref().is_some_and(|deferred| Instant::now() < deferred.retry_at) {
            return Ok(0);
        }
        let mut budget = InventoryBudget::new(signal);
        budget.check_signal()?;
        let garbage = match inventory_garbage(&home, &dir, &mut budget) {
            Ok(garbage) => {
                clear_capacity_deferral(&home);
                garbage
            }
            Err(err) => {
                if let Some(limit) = err
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<InventoryCapacity>())
                {
                    defer_capacity(&home, limit, previous.as_ref());
                }
                return Err(err);
            }
        };
        // Neither marking nor candidate enumeration can leave a partial
        // inventory eligible for deletion.
        if !home_retention_enabled(&home) {
            return Ok(0);
        }
        let count = garbage.sweep(&dir, &budget)?;
        tracing::info!(removed = count, "home payload collection finished");
        Ok(count)
    })
    .await
    .map_err(io::Error::other)?
}

fn inventory_garbage(
    home: &Path,
    dir: &Path,
    budget: &mut InventoryBudget,
) -> io::Result<Keys> {
    let mut inventory = Inventory::scan(dir, budget)?;
    mark_home(home, dir, &mut inventory, budget)?;
    inventory.finish(dir, budget)
}

fn direct(path: &Path) -> io::Result<()> {
    if fs::canonicalize(path)? != path {
        return Err(io::Error::other("indirect retention path"));
    }
    Ok(())
}

fn mark_home(
    home: &Path,
    payload_directory: &Path,
    retained: &mut Inventory,
    budget: &mut InventoryBudget,
) -> io::Result<()> {
    let sessions = home.join(crate::SESSIONS_SUBDIR);
    let archives = home.join(crate::ARCHIVED_SESSIONS_SUBDIR);
    // Authoritative sources: sessions, archives, loose legacy files (with
    // arbitrary names), and JSONL exports outside reserved bookkeeping.
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        budget.yield_if_busy()?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let path = entry.path();
        if is_home_bookkeeping(&path, &name, kind, budget)? {
            continue;
        }
        budget.visit_entry(home)?;
        direct(&path)?;
        if kind.is_file() && !is_home_database_file(&path, &name)? {
            mark_file(&path, retained, false, budget)?;
        } else if kind.is_dir() && path != payload_directory && path != sessions && path != archives {
            mark_tree(
                &path,
                MarkTree::Exports(payload_directory),
                0,
                retained,
                budget,
            )?;
        }
    }
    // Resolve the named histories explicitly even on filesystems where the
    // directory iterator can return a different spelling. A dangling link is
    // not the same as an absent history root.
    for path in [sessions, archives] {
        match fs::symlink_metadata(&path) {
            Ok(_) => mark_tree(&path, MarkTree::History, 0, retained, budget)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum MarkTree<'a> {
    History,
    Exports(&'a Path),
}

fn mark_tree(
    parent: &Path,
    tree: MarkTree<'_>,
    depth: usize,
    retained: &mut Inventory,
    budget: &mut InventoryBudget,
) -> io::Result<()> {
    if depth >= MAX_MARK_DEPTH {
        return Err(capacity_error(CapacityLimit::Depth, parent));
    }
    budget.yield_if_busy()?;
    if matches!(tree, MarkTree::History) {
        direct(parent)?;
    }
    // Traverse depth-first without accumulating every sibling path.
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        budget.visit_entry(parent)?;
        let p = entry.path();
        match tree {
            MarkTree::History => {
                direct(&p)?;
                let m = fs::symlink_metadata(&p)?;
                if m.is_dir() {
                    mark_tree(&p, tree, depth + 1, retained, budget)?;
                } else if m.is_file() {
                    mark_file(&p, retained, true, budget)?;
                }
            }
            MarkTree::Exports(payload_directory) => {
                // Saved exports can explicitly select this pool. Preserve their
                // JSONL copies without following redirected directories.
                let kind = entry.file_type()?;
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if kind.is_dir() {
                    let canonical = fs::canonicalize(&p)?;
                    if canonical == p {
                        mark_tree(&p, tree, depth + 1, retained, budget)?;
                    } else if canonical == payload_directory {
                        return Err(io::Error::other(ALIASED_PAYLOAD_STORE));
                    }
                } else if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                    direct(&p)?;
                    mark_file(&p, retained, true, budget)?;
                } else if name == super::PAYLOAD_DIRECTORY
                    && fs::canonicalize(&p)? == payload_directory
                {
                    return Err(io::Error::other(ALIASED_PAYLOAD_STORE));
                }
            }
        }
    }
    Ok(())
}

struct InventoryBudget {
    yield_signal: PathBuf,
    last_poll: Cell<Instant>,
    entries_left: usize,
    mark_bytes_left: Cell<u64>,
    compressed_bytes_left: Cell<u64>,
}

impl InventoryBudget {
    fn new(yield_signal: PathBuf) -> Self {
        Self {
            yield_signal,
            last_poll: Cell::new(Instant::now()),
            entries_left: MAX_INVENTORY_ENTRIES,
            mark_bytes_left: Cell::new(MAX_MARK_BYTES),
            compressed_bytes_left: Cell::new(MAX_COMPRESSED_MARK_BYTES),
        }
    }

    fn check_signal(&self) -> io::Result<()> {
        if self.yield_signal.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "foreground rollout operation waiting",
            ));
        }
        Ok(())
    }

    fn yield_if_busy(&self) -> io::Result<()> {
        if self.last_poll.get().elapsed() >= Duration::from_millis(50) {
            self.last_poll.set(Instant::now());
            self.check_signal()?;
        }
        Ok(())
    }


    fn visit_entry(&mut self, parent: &Path) -> io::Result<()> {
        self.yield_if_busy()?;
        self.entries_left = self
            .entries_left
            .checked_sub(1)
            .ok_or_else(|| capacity_error(CapacityLimit::Entries, parent))?;
        Ok(())
    }
}

struct MarkReader<'a, R> {
    inner: R,
    budget: &'a InventoryBudget,
    bytes_left: &'a Cell<u64>,
    limit: CapacityLimit,
    path: &'a Path,
}

impl<R: Read> Read for MarkReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.budget.yield_if_busy()?;
        let remaining = self.bytes_left.get();
        // Permit an EOF probe when exactly at the limit, but never present a
        // budget cutoff as EOF: the caller must not sweep a partial inventory.
        let allowed = usize::try_from(remaining.max(1)).unwrap_or(usize::MAX);
        let len = buf.len().min(allowed);
        let n = self.inner.read(&mut buf[..len])?;
        let remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| capacity_error(self.limit, self.path))?;
        self.bytes_left.set(remaining);
        Ok(n)
    }
}

fn is_zstd(path: &Path) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("zst"))
}

fn mark_file(
    path: &Path,
    retained: &mut Inventory,
    history: bool,
    budget: &InventoryBudget,
) -> io::Result<()> {
    let (mut file, metadata) = codex_file_system::open_regular_file_for_read(path)?;
    let compressed = is_zstd(path);
    // NTFS directory enumeration can lag a write through another hard link.
    if !compressed && metadata.len() < 64 {
        return Ok(());
    }
    let input: Box<dyn Read> = if compressed && !records::plain_alternate(path, &mut file, budget)? {
        // Limit encoded input too: a decoder can consume many bytes without
        // producing output (for example when it skips frames).
        Box::new(zstd::stream::read::Decoder::new(MarkReader {
            inner: file,
            budget,
            bytes_left: &budget.compressed_bytes_left,
            limit: CapacityLimit::CompressedBytes,
            path,
        })?)
    } else {
        Box::new(file)
    };
    let reader = BufReader::with_capacity(
        128 * 1024,
        MarkReader {
            inner: input,
            budget,
            bytes_left: &budget.mark_bytes_left,
            limit: CapacityLimit::DecodedBytes,
            path,
        },
    );
    records::mark(reader, path, retained, history)
}
