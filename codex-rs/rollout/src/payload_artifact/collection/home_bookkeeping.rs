//! Owns which files at the top of a home are bookkeeping rather than history.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::io;
use std::path::Path;

use super::InventoryBudget;
use super::MarkReader;
use super::POLICY_FILE;
use super::capacity::CapacityLimit;
use super::is_zstd;
use super::records;

// Larger or compressed config redirects are ambiguous, not safe to exempt.
const MAX_CONFIG_REDIRECT_PROBE_BYTES: u64 = 1024 * 1024;

pub(super) fn is_home_bookkeeping(
    path: &Path,
    name: &OsStr,
    kind: fs::FileType,
    budget: &InventoryBudget,
) -> io::Result<bool> {
    let Some(name) = name.to_str() else {
        return Ok(false);
    };
    // These directories are reserved for ownership, not export or recovery.
    // In particular, never walk or remove persistent per-thread lock files or the
    // queued input that its queue owns.
    let owned_directory = matches!(name, "thread-writer-locks" | "thread-queue-locks" | "thread-queue-files");
    if !kind.is_symlink() {
        return Ok(owned_directory && kind.is_dir());
    }
    // A regular file with a configuration name is scanned like any other. Only
    // recognized bookkeeping redirects may bypass the direct-path check; a
    // wrong-kind target can still be an export tree or a loose rollout.
    let config = matches!(name, "config.toml" | "auth.json" | ".env" | POLICY_FILE);
    let database = home_database_kind(name);
    if !owned_directory && !config && database.is_none() {
        return Ok(false);
    }
    match fs::metadata(path) {
        Ok(target) if owned_directory => Ok(target.is_dir()),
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
    // No build writes trim-experience-v1 any more. Trial builds left it in some homes.
    if matches!(stem, "workspace-ledger-v1" | "thread-queues" | "trim-experience-v1") {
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

pub(super) fn is_home_database_file(path: &Path, name: &OsStr) -> io::Result<bool> {
    let Some(kind) = name.to_str().and_then(home_database_kind) else {
        return Ok(false);
    };
    // A loose rollout can have an unconventional name, even a database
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
