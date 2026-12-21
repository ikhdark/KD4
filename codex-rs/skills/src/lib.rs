//! Install the embedded system skills under the selected Codex home.
//! The skills extension selects and renders skills for a turn; installation does neither.

use codex_utils_absolute_path::AbsolutePathBuf;
use include_dir::Dir;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::Hash;
use std::hash::Hasher;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

use thiserror::Error;

const SYSTEM_SKILLS_DIR: Dir = include_dir::include_dir!("$OUT_DIR/bundled-skills");

const SYSTEM_SKILLS_DIR_NAME: &str = ".system";
const SYSTEM_SKILLS_BACKUP_DIR_NAME: &str = ".system-backup";
const SKILLS_DIR_NAME: &str = "skills";
const SYSTEM_SKILLS_MARKER_FILENAME: &str = ".codex-system-skills.marker";
const SYSTEM_SKILLS_MARKER_SALT: &str = "v1";
const SYSTEM_SKILLS_STAGING_PREFIX: &str = ".system-staging-";

/// Returns the on-disk cache location for embedded system skills from an absolute CODEX_HOME.
pub fn system_cache_root_dir(codex_home: &AbsolutePathBuf) -> AbsolutePathBuf {
    codex_home
        .join(SKILLS_DIR_NAME)
        .join(SYSTEM_SKILLS_DIR_NAME)
}

/// Installs embedded system skills into `CODEX_HOME/skills/.system`.
///
/// Stages a complete replacement before publishing it. Shared-home writers are
/// serialized, and a failed publication restores the previous installation.
///
/// To avoid doing unnecessary work on every startup, a marker file is written
/// with a fingerprint of the embedded directory. When the marker matches, the
/// install is skipped.
pub fn install_system_skills(codex_home: &AbsolutePathBuf) -> Result<(), SystemSkillsError> {
    static EMBEDDED_FINGERPRINT: OnceLock<String> = OnceLock::new();
    let expected_fingerprint = EMBEDDED_FINGERPRINT.get_or_init(embedded_system_skills_fingerprint);
    let _lock = lock_system_skills(codex_home)?;
    let skills_root_dir = codex_home.join(SKILLS_DIR_NAME);
    let backup = skills_root_dir.join(SYSTEM_SKILLS_BACKUP_DIR_NAME);
    let dest_system = system_cache_root_dir(codex_home);
    let mut previous = cache_metadata(dest_system.as_path())
        .map_err(|source| SystemSkillsError::io("inspect system skills cache", source))?;
    let restore_backup = || {
        fs::rename(backup.as_path(), dest_system.as_path())
            .map_err(|source| SystemSkillsError::io("restore system skills backup", source))
    };

    // Recover a process exit between moving the previous entry and publishing the new one.
    if let Some(backup_metadata) = cache_metadata(backup.as_path())
        .map_err(|source| SystemSkillsError::io("inspect system skills backup", source))?
    {
        if previous.is_some() {
            remove_cache_entry(backup.as_path(), &backup_metadata).map_err(|source| {
                SystemSkillsError::io("remove previous system skills backup", source)
            })?;
        } else {
            restore_backup()?;
            previous = Some(backup_metadata);
        }
    }

    let marker_path = dest_system.join(SYSTEM_SKILLS_MARKER_FILENAME);
    if previous.as_ref().is_some_and(fs::Metadata::is_dir)
        && read_marker(&marker_path).is_ok_and(|marker| marker == expected_fingerprint.as_str())
    {
        return Ok(());
    }

    remove_abandoned_staging_dirs(&skills_root_dir);
    let staging = tempfile::Builder::new()
        .prefix(SYSTEM_SKILLS_STAGING_PREFIX)
        .tempdir_in(skills_root_dir.as_path())
        .map_err(|source| SystemSkillsError::io("create system skills staging dir", source))?;
    let staged_system = AbsolutePathBuf::from_absolute_path(staging.path())
        .map_err(|source| SystemSkillsError::io("resolve system skills staging dir", source))?;
    write_embedded_dir(&SYSTEM_SKILLS_DIR, &staged_system)?;
    fs::write(
        staged_system.join(SYSTEM_SKILLS_MARKER_FILENAME).as_path(),
        format!("{expected_fingerprint}\n"),
    )
    .map_err(|source| SystemSkillsError::io("write system skills marker", source))?;

    let had_previous = previous.is_some();
    if had_previous {
        fs::rename(dest_system.as_path(), backup.as_path()).map_err(|source| {
            SystemSkillsError::io("back up existing system skills dir", source)
        })?;
    }
    if let Err(source) = fs::rename(staging.path(), dest_system.as_path()) {
        if had_previous {
            restore_backup()?;
        }
        return Err(SystemSkillsError::io("publish system skills dir", source));
    }
    if let Some(previous) = previous {
        remove_cache_entry(backup.as_path(), &previous)
            .map_err(|source| SystemSkillsError::io("remove system skills backup", source))?;
    }
    Ok(())
}

fn cache_metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_cache_entry(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if metadata.file_type().is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Staging directories are removed by `TempDir`'s destructor, which does not run when an
/// installer process is killed. Every installer holds the shared lock, so any staging directory
/// seen here belongs to an abandoned install. Reap them on replacement or removal,
/// not on every matching-marker lookup. Cleanup errors do not prevent publication.
fn remove_abandoned_staging_dirs(skills_root_dir: &AbsolutePathBuf) {
    let Ok(entries) = fs::read_dir(skills_root_dir.as_path()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(SYSTEM_SKILLS_STAGING_PREFIX)
            && entry.file_type().is_ok_and(|file_type| file_type.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn lock_system_skills(codex_home: &AbsolutePathBuf) -> Result<fs::File, SystemSkillsError> {
    let root = codex_home.join(SKILLS_DIR_NAME);
    fs::create_dir_all(root.as_path())
        .map_err(|source| SystemSkillsError::io("create skills root dir", source))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".system.lock").as_path())
        .map_err(|source| SystemSkillsError::io("open system skills lock", source))?;
    lock.lock()
        .map_err(|source| SystemSkillsError::io("lock system skills installation", source))?;
    Ok(lock)
}

/// Remove cached system skills using the same shared-home lock as installation.
pub fn uninstall_system_skills(codex_home: &AbsolutePathBuf) -> Result<(), SystemSkillsError> {
    let _lock = lock_system_skills(codex_home)?;
    let skills_root_dir = codex_home.join(SKILLS_DIR_NAME);
    for path in [
        system_cache_root_dir(codex_home),
        skills_root_dir.join(SYSTEM_SKILLS_BACKUP_DIR_NAME),
    ] {
        if let Some(metadata) = cache_metadata(path.as_path())
            .map_err(|source| SystemSkillsError::io("inspect system skills cache", source))?
        {
            remove_cache_entry(path.as_path(), &metadata)
                .map_err(|source| SystemSkillsError::io("remove system skills dir", source))?;
        }
    }
    remove_abandoned_staging_dirs(&skills_root_dir);
    Ok(())
}

fn read_marker(path: &AbsolutePathBuf) -> Result<String, SystemSkillsError> {
    Ok(fs::read_to_string(path.as_path())
        .map_err(|source| SystemSkillsError::io("read system skills marker", source))?
        .trim()
        .to_string())
}

fn embedded_system_skills_fingerprint() -> String {
    let mut items = Vec::new();
    collect_fingerprint_items(&SYSTEM_SKILLS_DIR, &mut items);
    items.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    let mut hasher = DefaultHasher::new();
    SYSTEM_SKILLS_MARKER_SALT.hash(&mut hasher);
    for (path, contents_hash) in items {
        path.hash(&mut hasher);
        contents_hash.hash(&mut hasher);
    }
    format!("{:x}", hasher.finish())
}

fn collect_fingerprint_items(dir: &Dir<'_>, items: &mut Vec<(String, Option<u64>)>) {
    for entry in dir.entries() {
        match entry {
            include_dir::DirEntry::Dir(subdir) => {
                items.push((subdir.path().to_string_lossy().to_string(), None));
                collect_fingerprint_items(subdir, items);
            }
            include_dir::DirEntry::File(file) => {
                let mut file_hasher = DefaultHasher::new();
                file.contents().hash(&mut file_hasher);
                items.push((
                    file.path().to_string_lossy().to_string(),
                    Some(file_hasher.finish()),
                ));
            }
        }
    }
}

/// Writes the embedded `include_dir::Dir` to disk under `dest`.
///
/// Preserves the embedded directory structure.
fn write_embedded_dir(dir: &Dir<'_>, dest: &AbsolutePathBuf) -> Result<(), SystemSkillsError> {
    fs::create_dir_all(dest.as_path())
        .map_err(|source| SystemSkillsError::io("create system skills dir", source))?;

    for entry in dir.entries() {
        match entry {
            include_dir::DirEntry::Dir(subdir) => {
                let subdir_dest = dest.join(subdir.path());
                fs::create_dir_all(subdir_dest.as_path()).map_err(|source| {
                    SystemSkillsError::io("create system skills subdir", source)
                })?;
                write_embedded_dir(subdir, dest)?;
            }
            include_dir::DirEntry::File(file) => {
                let path = dest.join(file.path());
                if let Some(parent) = path.as_path().parent() {
                    fs::create_dir_all(parent).map_err(|source| {
                        SystemSkillsError::io("create system skills file parent", source)
                    })?;
                }
                fs::write(path.as_path(), file.contents())
                    .map_err(|source| SystemSkillsError::io("write system skill file", source))?;
            }
        }
    }

    Ok(())
}

#[derive(Debug, Error)]
pub enum SystemSkillsError {
    #[error("io error while {action}: {source}")]
    Io {
        action: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl SystemSkillsError {
    fn io(action: &'static str, source: std::io::Error) -> Self {
        Self::Io { action, source }
    }
}
