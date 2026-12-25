//! Owns retiring a deleted thread's files outside its rollout.

use std::path::Path;
use std::path::PathBuf;

/// Receiver mail is retired under the existing per-thread storage owner.
pub fn thread_mailbox_path(home: &Path, id: codex_protocol::ThreadId) -> PathBuf {
    home.join("agent-mailbox").join(format!("{id}.json"))
}

fn auxiliary_paths(id: codex_protocol::ThreadId) -> [PathBuf; 7] {
    [
        PathBuf::from("tool-history").join(format!("{id}.json")),
        PathBuf::from("tool-history").join(format!("{id}.journal.jsonl")),
        PathBuf::from("tool-history").join(format!("{id}.attempts")),
        PathBuf::from("tool-history").join(format!("{id}.attempts-migration")),
        // Retire files from older versions even though command execution no longer writes them.
        PathBuf::from("command-execution-cache").join(format!("{id}.json")),
        PathBuf::from("code-mode-state").join(format!("{id}.json")),
        thread_mailbox_path(Path::new(""), id),
    ]
}

fn auxiliary_owners(
    home: &Path,
    id: codex_protocol::ThreadId,
) -> std::io::Result<Vec<std::fs::File>> {
    // All acquisitions are nonblocking. Stable lock files are never staged or
    // unlinked: sessions, detached cache commits and snapshot runtimes share them.
    let mut owners = Vec::new();
    for relative in [
        PathBuf::from("tool-output-residency").join(format!("{id}.lock")),
        PathBuf::from("tool-history").join(format!(".{id}.owner.lock")),
        PathBuf::from("code-mode-state").join(format!("{id}.lock")),
    ] {
        let path = home.join(relative);
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| std::io::Error::other("owner has no parent"))?,
        )?;
        let owner = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        owner.try_lock().map_err(std::io::Error::from)?;
        owners.push(owner);
    }
    Ok(owners)
}

const STORAGE_RETIRED_MARKER: &[u8] = b"KD4_THREAD_STORAGE_RETIRED_V1\n";

pub(super) fn storage_retired_marker_path(home: &Path, id: codex_protocol::ThreadId) -> PathBuf {
    home.join("tool-history").join(format!("{id}.retired"))
}

pub(super) fn validate_storage_retired_marker(path: &Path) -> std::io::Result<()> {
    use std::io::Read;
    let invalid_marker = || std::io::Error::other("invalid retired storage marker; files retained");
    let file = codex_rollout::open_regular_rollout_identity_file(path)?;
    if file.metadata()?.len() != STORAGE_RETIRED_MARKER.len() as u64
        || std::fs::canonicalize(path)? != path
    {
        return Err(invalid_marker());
    }
    let mut contents = Vec::new();
    file.take(STORAGE_RETIRED_MARKER.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    if contents != STORAGE_RETIRED_MARKER {
        return Err(invalid_marker());
    }
    Ok(())
}

pub(super) fn mark_storage_retired(home: &Path, id: codex_protocol::ThreadId) -> std::io::Result<()> {
    let directory = home.join("tool-history");
    std::fs::create_dir_all(&directory)?;
    let home = std::fs::canonicalize(home)?;
    let path = storage_retired_marker_path(&home, id);
    let directory = home.join("tool-history");
    if std::fs::canonicalize(&directory)? != directory {
        return Err(std::io::Error::other(
            "indirect retired storage marker directory; files retained",
        ));
    }
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return validate_storage_retired_marker(&path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // Publish only complete, synced bytes. The temporary file owns cleanup
    // on failure; no path here overwrites or removes an existing marker.
    let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
    std::io::Write::write_all(staged.as_file_mut(), STORAGE_RETIRED_MARKER)?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_storage_retired_marker(&path)
        }
        Err(error) => Err(error.error),
    }
}

pub(super) fn retire_auxiliary_storage(home: &Path, id: codex_protocol::ThreadId) -> std::io::Result<()> {
    let _owners = auxiliary_owners(home, id)?;
    let home = std::fs::canonicalize(home)?;
    for relative in auxiliary_paths(id) {
        let path = home.join(relative);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || std::fs::canonicalize(&path)? != path {
            return Err(std::io::Error::other("indirect auxiliary storage retained"));
        }
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub(super) const AUXILIARY_RETIREMENT_PENDING: &str = ".auxiliary-retirement.pending";
