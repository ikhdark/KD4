//! Owns the durable SQLite quarantine intent and reconciliation before a pool opens.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use codex_file_system::{
    file_identity, file_link_count, lock_directory_chain, validate_pinned_directories,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::{
    BACKUP_DIR_NAME, BackupDirectory, RuntimeDbBackup, file_name, partial_backup_error, sqlite_paths,
};

/// Separate openers collect their own notices but retain the same initializer
/// locks, including when shutdown detaches a blocking filesystem operation.
#[derive(Clone)]
pub(in crate::runtime) struct Initialization {
    owners: Arc<Vec<File>>,
    pub(in crate::runtime) backups: Vec<RuntimeDbBackup>,
}

impl Initialization {
    pub(in crate::runtime) fn new(owners: Vec<File>) -> Self {
        Self {
            owners: Arc::new(owners),
            backups: Vec::new(),
        }
    }

    pub(in crate::runtime) async fn resume_pending(&mut self, path: &Path) -> io::Result<()> {
        match tokio::fs::symlink_metadata(marker_path(path)).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => self.quarantine(path, Operation::Resume).await,
        }
    }

    pub(in crate::runtime) async fn backup(&mut self, path: &Path) -> io::Result<()> {
        self.quarantine(path, Operation::Start).await
    }

    async fn quarantine(&mut self, path: &Path, operation: Operation) -> io::Result<()> {
        let owners = Arc::clone(&self.owners);
        let path = path.to_owned();
        let backups = tokio::task::spawn_blocking(move || {
            let _owners = owners;
            quarantine(&path, operation)
        })
        .await
        .map_err(io::Error::other)??;
        self.backups.extend(backups);
        Ok(())
    }
}

enum Operation {
    Start,
    Resume,
}

type FileId = (u64, [u8; 16]);

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    id: FileId,
    sha256: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    version: u8,
    database: String,
    home_id: FileId,
    directory: BackupDirectory,
    directory_id: FileId,
    // Fixed in sqlite_paths order. Absence is also part of the evidence.
    files: [Option<Identity>; 4],
}

const VERSION: u8 = 1;
const MAX_INTENT_BYTES: u64 = 8192;

fn marker_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".backup-pending");
    PathBuf::from(name)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unprovable SQLite quarantine state")
}

fn open_regular(path: &Path) -> io::Result<Option<File>> {
    let file = match File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || file_link_count(&file)? != 1
    {
        return Err(invalid());
    }
    Ok(Some(file))
}

// A retained handle denies writes, so later checks of the same live file ID
// need not re-read a potentially large database. Always re-open the name.
fn capture(path: &Path, held: &mut Vec<(File, Identity)>) -> io::Result<Option<Identity>> {
    let Some(mut file) = open_regular(path)? else {
        return Ok(None);
    };
    let id = file_identity(&file)?;
    if let Some((_, identity)) = held.iter().find(|(_, identity)| identity.id == id) {
        return Ok(Some(*identity));
    }
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    let identity = Identity {
        id,
        sha256: digest.finalize().into(),
    };
    held.push((file, identity));
    Ok(Some(identity))
}

fn publish(intent: &Intent, directory: &Path, marker: &Path) -> io::Result<()> {
    let bytes = serde_json::to_vec(intent).map_err(io::Error::other)?;
    let staged = directory.join(file_name(marker)?);
    let mut file = File::create_new(&staged)?;
    file.write_all(&bytes)?;
    file.write_all(&Sha256::digest(&bytes))?;
    file.sync_all()?;
    drop(file);
    // A crash during the write leaves only an unpublished file in a new
    // directory. A visible marker always precedes any database move.
    move_exclusive(&staged, marker)
}

fn load(marker: &Path) -> io::Result<(File, Intent)> {
    let file = open_regular(marker)?.ok_or_else(invalid)?;
    let mut bytes = Vec::new();
    (&file).take(MAX_INTENT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() <= 32 || bytes.len() as u64 > MAX_INTENT_BYTES {
        return Err(invalid());
    }
    let (body, seal) = bytes.split_at(bytes.len() - 32);
    if &Sha256::digest(body)[..] != seal {
        return Err(invalid());
    }
    let intent = serde_json::from_slice(body).map_err(|_| invalid())?;
    Ok((file, intent))
}

/// Canonical home plus fixed/generated names only. No replacement, no
/// cross-volume copy, and no successful return before the move is flushed.
fn move_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let source = wide(source);
    let destination = wide(destination);
    // SAFETY: both paths are live, NUL-terminated UTF-16 buffers.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn quarantine(path: &Path, operation: Operation) -> io::Result<Vec<RuntimeDbBackup>> {
    let requested_home = path.parent().ok_or_else(invalid)?;
    let home = fs::canonicalize(requested_home)?;
    let database = file_name(path)?.to_str().ok_or_else(invalid)?;
    let db = home.join(database);
    let marker = marker_path(&db);
    let parent = home.join(BACKUP_DIR_NAME);
    let home_pins = lock_directory_chain(&home)?;
    let home_id = file_identity(home_pins.last().ok_or_else(invalid)?)?;
    let mut held = Vec::new();
    if let Operation::Start = operation {
        let mut files = [None; 4];
        for (slot, source) in files.iter_mut().zip(sqlite_paths(&db)) {
            *slot = capture(&source, &mut held)?;
        }
        if files[0].is_none() {
            return Err(invalid());
        }
        fs::create_dir_all(&parent)?;
        let _parent_pins = lock_directory_chain(&parent)?;
        let directory = BackupDirectory::create(&parent)?;
        let destination = directory.path(&parent);
        let pins = lock_directory_chain(&destination)?;
        let intent = Intent {
            version: VERSION,
            database: database.to_owned(),
            home_id,
            directory,
            directory_id: file_identity(pins.last().ok_or_else(invalid)?)?,
            files,
        };
        publish(&intent, &destination, &marker)?;
    }
    let result = (|| {
        let (witness, intent) = load(&marker)?;
        if intent.version != VERSION
            || intent.database != database
            || intent.home_id != home_id
            || intent.files[0].is_none()
        {
            return Err(invalid());
        }
        let directory = intent.directory.path(&parent);
        let pins = lock_directory_chain(&directory)?;
        if file_identity(pins.last().ok_or_else(invalid)?)? != intent.directory_id {
            return Err(invalid());
        }
        let mut progress = inspect(&intent, &db, &directory, &mut held)?;
        while let Some(next) = progress.backups.get(progress.moved) {
            let moved = (|| {
                validate_pinned_directories(&pins)?;
                let source = capture(&next.original_path, &mut held)?.ok_or_else(invalid)?;
                if intent.files.iter().flatten().nth(progress.moved) != Some(&source) {
                    return Err(invalid());
                }
                move_exclusive(&next.original_path, &next.backup_path)
            })();
            if let Err(error) = moved {
                progress.backups.truncate(progress.moved);
                return Err(partial_backup_error(error, progress.backups));
            }
            progress.moved += 1;
        }
        // Even an all-moved restart must prove the complete terminal state
        // before the next SQLite connection can create a fresh main file.
        let finish = (|| {
            validate_pinned_directories(&pins)?;
            let final_state = inspect(&intent, &db, &directory, &mut held)?;
            let current = open_regular(&marker)?.ok_or_else(invalid)?;
            if final_state.moved != progress.backups.len()
                || file_identity(&current)? != file_identity(&witness)?
            {
                return Err(invalid());
            }
            fs::remove_file(&marker)
        })();
        match finish {
            Ok(()) => Ok(progress.backups),
            Err(error) => Err(partial_backup_error(error, progress.backups)),
        }
    })();
    let mut backups = result.map_err(|error| incomplete(&marker, error))?;
    // Keep the public paths in the caller's SQLite-home spelling.
    for backup in &mut backups {
        for location in [&mut backup.original_path, &mut backup.backup_path] {
            if let Ok(relative) = location.strip_prefix(&home) {
                *location = requested_home.join(relative);
            }
        }
    }
    Ok(backups)
}

fn incomplete(marker: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!(
        "incomplete database backup: {}; reconcile the database and sidecars with {BACKUP_DIR_NAME} before clearing the marker: {error}",
        marker.display()
    ))
}

struct Progress {
    backups: Vec<RuntimeDbBackup>,
    moved: usize,
}

fn inspect(
    intent: &Intent,
    db: &Path,
    directory: &Path,
    held: &mut Vec<(File, Identity)>,
) -> io::Result<Progress> {
    let mut backups = Vec::new();
    let mut moved = 0;
    for (original_path, expected) in sqlite_paths(db).into_iter().zip(intent.files) {
        let backup_path = directory.join(file_name(&original_path)?);
        let source = capture(&original_path, held)?;
        let destination = capture(&backup_path, held)?;
        match (expected, source, destination) {
            (None, None, None) => continue,
            (Some(expected), Some(found), None) if found == expected => {}
            (Some(expected), None, Some(found)) if found == expected && moved == backups.len() => {
                moved += 1;
            }
            // Both, neither, a changed identity, an unexpected sidecar or
            // any non-prefix set of completed moves is not our transaction.
            _ => return Err(invalid()),
        }
        backups.push(RuntimeDbBackup {
            original_path,
            backup_path,
        });
    }
    let entries = fs::read_dir(directory)?.try_fold(0, |count, entry| entry.map(|_| count + 1))?;
    if entries != moved {
        return Err(invalid());
    }
    Ok(Progress { backups, moved })
}
