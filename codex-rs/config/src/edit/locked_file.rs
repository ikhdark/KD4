//! Owns the locked change of a config file: the target lock is held from read through publication.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_file_system::AtomicWriteLock;
use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use toml_edit::DocumentMut;

use crate::CONFIG_TOML_FILE;

/// A config file whose resolved target no cooperating writer can change until this is dropped.
pub(super) struct LockedConfigFile {
    path: PathBuf,
    _lock: AtomicWriteLock,
}

impl LockedConfigFile {
    pub(super) fn acquire(config_path: &Path) -> io::Result<Self> {
        let (paths, lock) = acquire_resolved_atomic_write_lock(config_path)?;
        Ok(Self {
            path: paths.write_path,
            _lock: lock,
        })
    }

    /// The physical file behind any symlinks.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// A missing file reads as an empty one.
    pub(super) fn read(&self) -> io::Result<String> {
        match std::fs::read_to_string(&self.path) {
            Ok(contents) => Ok(contents),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(err) => Err(err),
        }
    }

    pub(super) fn publish(&self, contents: &str) -> io::Result<()> {
        write_atomically(&self.path, contents)
    }
}

pub(super) struct Edited<T> {
    /// False when the edit found nothing to do; the document is then discarded.
    pub(super) changed: bool,
    pub(super) outcome: T,
}

/// Applies `edit` to the parsed contents and returns the bytes to publish, or
/// `None` when the file already has them.
pub(super) fn stage_edit<T, E: From<io::Error>>(
    contents: &str,
    edit: impl FnOnce(&mut DocumentMut) -> Result<Edited<T>, E>,
) -> Result<(T, Option<String>), E> {
    let mut doc = if contents.is_empty() {
        DocumentMut::new()
    } else {
        contents
            .parse::<DocumentMut>()
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
    };
    let Edited { changed, outcome } = edit(&mut doc)?;
    let updated = changed
        .then(|| doc.to_string())
        .filter(|updated| updated != contents);
    Ok((outcome, updated))
}

/// One complete edit of the user file in `codex_home`.
pub(super) fn edit_user_config<T>(
    codex_home: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> io::Result<Edited<T>>,
) -> io::Result<T> {
    let file = LockedConfigFile::acquire(&codex_home.join(CONFIG_TOML_FILE))?;
    let (outcome, updated) = stage_edit(&file.read()?, edit)?;
    if let Some(updated) = updated {
        file.publish(&updated)?;
    }
    Ok(outcome)
}
