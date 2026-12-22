//! Explicit cutover: only cooperating publishers and home-local recovery sources.
use std::cell::Cell;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod inventory;
mod records;

use inventory::{Inventory, Key, Keys};

// Limit source traversal separately from the partitioned content-addressed pool.
// If either inventory is incomplete, leave all payloads untouched.
const MAX_INVENTORY_ENTRIES: usize = 1_000_000;
const MAX_MARK_DEPTH: usize = 64;
const MAX_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_COMPRESSED_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;

const POLICY_FILE: &str = "archive-retention.policy";
// Larger or compressed config redirects are ambiguous, not safe to exempt.
const MAX_CONFIG_REDIRECT_PROBE_BYTES: u64 = 1024 * 1024;
const FIRST_CAPACITY_RETRY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CAPACITY_RETRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_DEFERRED_HOMES: usize = 16;

static CAPACITY_DEFERRALS: Mutex<Vec<CapacityDeferral>> = Mutex::new(Vec::new());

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

fn is_home_bookkeeping(
    path: &Path,
    name: &OsStr,
    kind: fs::FileType,
    budget: &InventoryBudget,
) -> io::Result<bool> {
    let Some(name) = name.to_str() else {
        return Ok(false);
    };
    // These directories are reserved for ownership, not export or recovery.
    // In particular, never walk or remove persistent per-thread lock files.
    let lock_directory = matches!(name, "thread-writer-locks" | "thread-queue-locks");
    if !kind.is_symlink() {
        return Ok(lock_directory && kind.is_dir());
    }
    // Regular loose configuration-named files retain legacy handling. Only
    // recognized bookkeeping redirects may bypass the direct-path check; a
    // wrong-kind target can still be an export tree or a loose rollout.
    let config = matches!(name, "config.toml" | "auth.json" | ".env" | POLICY_FILE);
    let database = home_database_kind(name);
    if !lock_directory && !config && database.is_none() {
        return Ok(false);
    }
    match fs::metadata(path) {
        Ok(target) if lock_directory => Ok(target.is_dir()),
        Ok(target) if config && target.is_file() => {
            is_non_reference_config_redirect(&fs::canonicalize(path)?, budget)
        }
        Ok(target) if target.is_file() => {
            is_home_database_file(&fs::canonicalize(path)?, OsStr::new(name))
        }
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err),
    }
}

fn is_non_reference_config_redirect(path: &Path, budget: &InventoryBudget) -> io::Result<bool> {
    if is_zstd(path) {
        return Ok(false);
    }
    let (file, _) = codex_file_system::open_regular_file_for_read(path)?;
    let mut bytes = Vec::new();
    MarkReader {
        inner: file,
        budget,
        bytes_left: &budget.mark_bytes_left,
        limit: CapacityLimit::DecodedBytes,
        path,
    }
    .take(MAX_CONFIG_REDIRECT_PROBE_BYTES + 1)
    .read_to_end(&mut bytes)?;

    // Redirects are only exempt when neither reader can resolve a reference.
    Ok((bytes.len() as u64) <= MAX_CONFIG_REDIRECT_PROBE_BYTES
        && !bytes.split(|b| *b == b'\n').any(records::possible_reference))
}

enum HomeDatabase {
    Main,
    Wal,
    SharedMemory,
    Journal,
}

fn home_database_kind(name: &str) -> Option<HomeDatabase> {
    // Only named Codex databases and their SQLite sidecars are reserved.
    // Generic .sqlite files can still be loose rollouts.
    let (name, kind) = if let Some(name) = name.strip_suffix("-wal") {
        (name, HomeDatabase::Wal)
    } else if let Some(name) = name.strip_suffix("-shm") {
        (name, HomeDatabase::SharedMemory)
    } else if let Some(name) = name.strip_suffix("-journal") {
        (name, HomeDatabase::Journal)
    } else {
        (name, HomeDatabase::Main)
    };
    let stem = name.strip_suffix(".sqlite")?;
    if stem == "workspace-ledger-v1" {
        return Some(kind);
    }
    ["state_", "logs_", "bugs_"]
        .into_iter()
        .any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|version| {
                !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .then_some(kind)
}

fn is_home_database_file(path: &Path, name: &OsStr) -> io::Result<bool> {
    let Some(kind) = name.to_str().and_then(home_database_kind) else {
        return Ok(false);
    };
    // A loose legacy rollout can have an unconventional name, even a database
    // name. Skip regular files only with positive evidence of the binary format.
    let mut header = [0; 32];
    let (mut file, metadata) = codex_file_system::open_regular_file_for_read(path)?;
    let size = metadata.len();
    match file.read_exact(&mut header) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(err) => return Err(err),
    }
    // Magic alone can also be a damaged first line preceding intact history.
    // Ambiguous regular files stay in the scan; redirects fail closed.
    let page_size = |n: u32| (512..=65536).contains(&n) && n.is_power_of_two();
    Ok(match kind {
        HomeDatabase::Main => {
            let page = match u16::from_be_bytes([header[16], header[17]]) {
                1 => 65536,
                n => u32::from(n),
            };
            header.starts_with(b"SQLite format 3\0")
                && page_size(page)
                && size.is_multiple_of(u64::from(page))
                && matches!(header[18], 1 | 2)
                && matches!(header[19], 1 | 2)
                && header[21..24] == [64, 32, 32]
        }
        HomeDatabase::Wal => {
            let page = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
            (header.starts_with(&[0x37, 0x7f, 0x06, 0x82])
                || header.starts_with(&[0x37, 0x7f, 0x06, 0x83]))
                && header[4..8] == 3_007_000_u32.to_be_bytes()
                && page_size(page)
        }
        HomeDatabase::SharedMemory => {
            header.starts_with(&3_007_000_u32.to_ne_bytes())
                && size.is_multiple_of(32768)
                && header[12] == 1
                && header[13] <= 1
        }
        HomeDatabase::Journal => {
            header.starts_with(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7])
                && page_size(u32::from_be_bytes([header[24], header[25], header[26], header[27]]))
                && size >= 512
        }
    })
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
                        return Err(io::Error::other("aliased payload store"));
                    }
                } else if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                    direct(&p)?;
                    mark_file(&p, retained, true, budget)?;
                } else if name == super::PAYLOAD_DIRECTORY
                    && fs::canonicalize(&p)? == payload_directory
                {
                    return Err(io::Error::other("aliased payload store"));
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapacityLimit {
    Depth,
    Entries,
    PartitionKeys,
    DecodedBytes,
    CompressedBytes,
    RecordBytes,
}

#[derive(Debug)]
struct InventoryCapacity {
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

fn capacity_error(limit: CapacityLimit, at: &Path) -> io::Error {
    io::Error::other(InventoryCapacity {
        limit,
        at: at.to_path_buf(),
    })
}

#[derive(Clone)]
struct CapacityDeferral {
    home: PathBuf,
    limit: CapacityLimit,
    retry_at: Instant,
    delay: Duration,
}

fn capacity_deferral(home: &Path) -> Option<CapacityDeferral> {
    CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|deferred| deferred.home == home)
        .cloned()
}

fn defer_capacity(home: &Path, limit: &InventoryCapacity, previous: Option<&CapacityDeferral>) {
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

fn clear_capacity_deferral(home: &Path) {
    CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|deferred| deferred.home != home);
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
