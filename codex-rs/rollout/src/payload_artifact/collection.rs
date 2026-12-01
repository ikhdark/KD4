//! Explicit cutover: only cooperating publishers and home-local recovery sources.
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

// Per-pass bounds, not a removal quota. If a complete inventory does not fit,
// defer collection rather than treating an unvisited reference as absent.
const MAX_INVENTORY_ENTRIES: usize = 1_000_000;
const MAX_MARK_DEPTH: usize = 64;
const MAX_RETAINED_HASHES: usize = 1_000_000;
const MAX_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_COMPRESSED_MARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;

const POLICY_FILE: &str = "archive-retention.policy";
// Larger or compressed config redirects are ambiguous, not safe to exempt.
const MAX_CONFIG_REDIRECT_PROBE_BYTES: u64 = 1024 * 1024;
const FIRST_CAPACITY_RETRY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CAPACITY_RETRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_DEFERRED_HOMES: usize = 16;

type PayloadHash = [u8; 64];

static CAPACITY_DEFERRALS: Mutex<Vec<CapacityDeferral>> = Mutex::new(Vec::new());

pub fn home_retention_enabled(home: &Path) -> bool {
    let path = home.join(POLICY_FILE);
    let expected = b"local-home-only:7-days\n";
    fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
        && fs::read(path).is_ok_and(|bytes| bytes == expected)
}

pub async fn collect_home_payloads(home: &Path) -> io::Result<usize> {
    let home = home.to_path_buf();
    let Some(home) = tokio::task::spawn_blocking(move || {
        if !home_retention_enabled(&home) {
            return Ok::<_, io::Error>(None);
        }
        let home = fs::canonicalize(home)?;
        // A deferred inventory need not take the move owner or scan staging.
        if unchanged_capacity_deferral(&home)
            .is_some_and(|deferred| Instant::now() < deferred.retry_at)
        {
            return Ok(None);
        }
        Ok(Some(home))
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
        let dir = home.join(super::PAYLOAD_DIRECTORY);
        if !dir.try_exists()? {
            return Ok(0);
        }
        direct(&dir)?;
        // Another pass may have recorded a deferral before we took the owner.
        let unchanged = unchanged_capacity_deferral(&home);
        if unchanged.as_ref().is_some_and(|deferred| Instant::now() < deferred.retry_at) {
            return Ok(0);
        }
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".retention.lock"))?;
        let signal = dir.join(".retention-yield");
        match fs::remove_file(&signal) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }
        match owner.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(0),
            Err(err) => return Err(err.into()),
        }
        let mut budget = InventoryBudget::new(signal);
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
                    let delay = unchanged.map_or(FIRST_CAPACITY_RETRY, |deferred| {
                        (deferred.delay * 2).min(MAX_CAPACITY_RETRY)
                    });
                    defer_capacity(&home, limit, delay);
                }
                return Err(err);
            }
        };
        // Neither marking nor candidate enumeration can leave a partial
        // inventory eligible for deletion.
        if !home_retention_enabled(&home) {
            return Ok(0);
        }
        let mut count = 0;
        for name in garbage {
            budget.yield_if_busy()?;
            fs::remove_file(dir.join(name))?;
            count += 1;
        }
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
) -> io::Result<Vec<OsString>> {
    let retained = mark_home(home, dir, budget)?;
    let mut garbage = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        budget.visit_entry(dir)?;
        let name = entry.file_name();
        let Some((hash, chunk)) = name.to_str().and_then(|s| {
            s.strip_suffix(".json")
                .map(|h| (h, false))
                .or_else(|| s.strip_suffix(".replay-zst").map(|h| (h, true)))
        }) else {
            continue;
        };
        let Ok(hash) = <&PayloadHash>::try_from(hash.as_bytes()) else {
            continue;
        };
        if hash
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            && !retained.contains(&(*hash, chunk))
            && entry.file_type()?.is_file()
        {
            direct(&entry.path())?;
            // Keep just the bounded filename, not a full path per candidate.
            garbage.push(name);
        }
    }
    Ok(garbage)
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
    budget: &mut InventoryBudget,
) -> io::Result<HashSet<(PayloadHash, bool)>> {
    let mut retained = HashSet::new();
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
        if kind.is_file()
            && (entry.metadata()?.len() >= 64 || is_zstd(&path))
            && !is_home_database_file(&path, &name)?
        {
            mark_file(&path, &mut retained, false, budget)?;
        } else if kind.is_dir() && path != payload_directory && path != sessions && path != archives {
            mark_tree(
                &path,
                MarkTree::Exports(payload_directory),
                0,
                &mut retained,
                budget,
            )?;
        }
    }
    // Resolve the named histories explicitly even on filesystems where the
    // directory iterator can return a different spelling. A dangling link is
    // not the same as an absent history root.
    for path in [sessions, archives] {
        match fs::symlink_metadata(&path) {
            Ok(_) => mark_tree(&path, MarkTree::History, 0, &mut retained, budget)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }
    }
    Ok(retained)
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

    // Every valid legacy reference recognized by mark_file contains this
    // literal marker. Do not follow a potential reference or accept a partial
    // classification of what may be a recovery source.
    Ok((bytes.len() as u64) <= MAX_CONFIG_REDIRECT_PROBE_BYTES
        && !bytes
            .windows(super::KIND_BYTES.len())
            .any(|window| window == super::KIND_BYTES))
}

enum HomeDatabase {
    Main,
    Wal,
    SharedMemory,
    Journal,
}

fn home_database_kind(name: &str) -> Option<HomeDatabase> {
    // Versioned state, log and bug-report databases and their SQLite sidecars
    // are Codex-owned. No generic extension is reserved for loose rollouts.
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
    let mut header = [0; 16];
    let (mut file, _) = codex_file_system::open_regular_file_for_read(path)?;
    match file.read_exact(&mut header) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(err) => return Err(err),
    }
    Ok(match kind {
        HomeDatabase::Main => &header == b"SQLite format 3\0",
        HomeDatabase::Wal => {
            header.starts_with(&[0x37, 0x7f, 0x06, 0x82])
                || header.starts_with(&[0x37, 0x7f, 0x06, 0x83])
        }
        HomeDatabase::SharedMemory => header.starts_with(&3_007_000_u32.to_ne_bytes()),
        HomeDatabase::Journal => {
            header.starts_with(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7])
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
    retained: &mut HashSet<(PayloadHash, bool)>,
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
                } else if m.is_file() && (m.len() >= 64 || is_zstd(&p)) {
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

#[derive(Clone, Copy, Debug)]
enum CapacityLimit {
    Depth,
    Entries,
    RetainedHashes,
    DecodedBytes,
    CompressedBytes,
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
            CapacityLimit::RetainedHashes => "retained hash limit",
            CapacityLimit::DecodedBytes => "decoded mark byte limit",
            CapacityLimit::CompressedBytes => "compressed mark byte limit",
        };
        write!(
            f,
            "home payload inventory capacity exceeded: {reason}; sweep skipped"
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

#[derive(Clone, PartialEq)]
struct CapacityObservation([Option<(SystemTime, u64)>; 7]);

impl CapacityObservation {
    fn for_home(home: &Path, at: &Path) -> Self {
        Self(
            [
                home,
                &home.join(POLICY_FILE),
                &home.join(crate::SESSIONS_SUBDIR),
                &home.join(crate::ARCHIVED_SESSIONS_SUBDIR),
                &home.join(super::PAYLOAD_DIRECTORY),
                at,
                at.parent().unwrap_or(at),
            ]
            .map(|path| {
                let metadata = fs::symlink_metadata(path).ok()?;
                Some((metadata.modified().ok()?, metadata.len()))
            }),
        )
    }
}

#[derive(Clone)]
struct CapacityDeferral {
    home: PathBuf,
    at: PathBuf,
    observation: CapacityObservation,
    retry_at: Instant,
    delay: Duration,
}

fn unchanged_capacity_deferral(home: &Path) -> Option<CapacityDeferral> {
    let deferred = CAPACITY_DEFERRALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|deferred| deferred.home == home)
        .cloned()?;
    (deferred.observation == CapacityObservation::for_home(home, &deferred.at)).then_some(deferred)
}

fn defer_capacity(home: &Path, limit: &InventoryCapacity, delay: Duration) {
    // This is a process-local retry hint, not a cache of marks. A cheap
    // observation rearms common changes immediately; a bounded retry detects
    // nested edits that don't affect any of these metadata stamps.
    let deferred = CapacityDeferral {
        home: home.to_path_buf(),
        at: limit.at.clone(),
        observation: CapacityObservation::for_home(home, &limit.at),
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

    fn yield_if_busy(&self) -> io::Result<()> {
        if self.last_poll.get().elapsed() >= Duration::from_millis(50) {
            self.last_poll.set(Instant::now());
            if self.yield_signal.try_exists()? {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "foreground payload publication waiting",
                ));
            }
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
    retained: &mut HashSet<(PayloadHash, bool)>,
    history: bool,
    budget: &InventoryBudget,
) -> io::Result<()> {
    let (file, _) = codex_file_system::open_regular_file_for_read(path)?;
    let input: Box<dyn Read> = if is_zstd(path) {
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
    let mut reader = BufReader::with_capacity(
        128 * 1024,
        MarkReader {
            inner: input,
            budget,
            bytes_left: &budget.mark_bytes_left,
            limit: CapacityLimit::DecodedBytes,
            path,
        },
    );
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take(super::INLINE_BYTES as u64 + 2)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if n >= super::INLINE_BYTES + 2 {
            if line.last() != Some(&b'\n') {
                reader.skip_until(b'\n')?;
            }
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let text = text.trim_end_matches(['\r', '\n']);
        if !super::may_be_reference(text) {
            continue;
        }
        // A non-JSON line mentioning the tag is not a readable reference.
        let Ok(record) = serde_json::from_str::<serde_json::Value>(text) else {
            if history || path.extension().is_some_and(|s| s == "jsonl" || s == "zst") {
                return Err(io::Error::other(
                    "ambiguous payload reference; sweep skipped",
                ));
            }
            // Other root siblings can still be non-rollout files. Only
            // independently decodable records can be loose rollout references.
            continue;
        };
        if record["type"] == super::KIND {
            let mut hash = record["payload"]["sha256"]
                .as_str()
                .and_then(|s| PayloadHash::try_from(s.as_bytes()).ok())
                .filter(|hash| hash.iter().all(u8::is_ascii_hexdigit))
                .ok_or_else(|| io::Error::other("invalid payload reference; sweep skipped"))?;
            hash.make_ascii_lowercase();
            if retained.len() >= MAX_RETAINED_HASHES && !retained.contains(&(hash, false)) {
                return Err(capacity_error(CapacityLimit::RetainedHashes, path));
            }
            retained.insert((hash, false));
            if let Some(blocks) = super::replay_chunks::manifest(&record["payload"])? {
                for (digest, _, _) in blocks {
                    let key = (
                        PayloadHash::try_from(digest.as_bytes()).map_err(io::Error::other)?,
                        true,
                    );
                    if retained.len() >= MAX_RETAINED_HASHES && !retained.contains(&key) {
                        return Err(capacity_error(CapacityLimit::RetainedHashes, path));
                    }
                    retained.insert(key);
                }
            }
        }
    }
    Ok(())
}
