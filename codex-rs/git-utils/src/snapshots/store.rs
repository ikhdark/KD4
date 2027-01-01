//! Owns where the snapshots of a checkout are stored, and for how long.

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::SystemTime;

use sha2::Digest;
use sha2::Sha256;

const FOLDER: &str = "workspace-snapshots";
const DAY: u64 = 24 * 60 * 60;
/// New objects go to another folder every week. The last two can be read.
const PERIOD_DAYS: u64 = 7;
const UNUSED_AFTER: Duration = Duration::from_secs(2 * PERIOD_DAYS * DAY);
const PERIOD_PREFIX: &str = "objects-";
const INDEX_PREFIX: &str = "index-";
const BUILD_PREFIX: &str = "build-";
const USED: &str = "used";
pub(super) const COPY_LOCK: &str = "copy.lock";

/// Speed over durability: a lost snapshot costs one comparison.
pub(super) const CONFIG: [(&str, &str); 6] = [
    ("core.safecrlf", "false"),
    ("core.fsync", "none"),
    ("core.looseCompression", "1"),
    ("core.longpaths", "true"),
    ("core.fsmonitor", "false"),
    // A split index would leave its shared part in the repository.
    ("core.splitIndex", "false"),
];

pub(super) fn harden(command: &mut Command) {
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", &format!("core.hooksPath={}", crate::DISABLED_HOOKS_PATH)]);
}

/// Where the snapshots and private copies of every checkout are.
pub fn folder(home: &Path) -> PathBuf {
    home.join(FOLDER)
}

pub(super) fn directory(home: &Path, root: &Path) -> PathBuf {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let digest = Sha256::digest(root.to_string_lossy().to_lowercase());
    let name = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect::<String>();
    folder(home).join(name)
}

/// The object folders of this moment.
pub(super) struct Objects {
    period: u64,
    pub(super) write_to: PathBuf,
    /// Git writes no object that it finds in one of these, so the folder of the last period is not
    /// among them: it goes first.
    pub(super) for_writing: OsString,
    pub(super) for_reading: OsString,
    /// Every folder that can hold an object of a snapshot.
    pub(super) readable: Vec<PathBuf>,
}

impl Objects {
    pub(super) fn current(directory: &Path, repository: &Path) -> std::io::Result<Self> {
        let period = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)
            .map_err(std::io::Error::other)?.as_secs() / (PERIOD_DAYS * DAY);
        let folder = |period: u64| directory.join(format!("{PERIOD_PREFIX}{period}"));
        let write_to = folder(period);
        if !write_to.is_dir() {
            std::fs::create_dir_all(&write_to)?;
            remove_earlier(directory, PERIOD_PREFIX, period.saturating_sub(1));
            remove_earlier(directory, INDEX_PREFIX, period);
        }
        let previous = Some(folder(period.saturating_sub(1))).filter(|folder| folder.is_dir());
        let others = std::iter::once(repository.to_path_buf()).chain(previous).collect::<Vec<_>>();
        let for_writing = std::env::join_paths([repository]).map_err(std::io::Error::other)?;
        let for_reading = std::env::join_paths(&others).map_err(std::io::Error::other)?;
        let readable = std::iter::once(write_to.clone()).chain(others).collect();
        Ok(Self { period, write_to, for_writing, for_reading, readable })
    }

    /// The index of the last snapshot. Each period begins with a new one, because an index names objects.
    pub(super) fn kept_index(&self, directory: &Path) -> PathBuf {
        directory.join(format!("{INDEX_PREFIX}{}", self.period))
    }

    /// Artifacts of builds in the private copy. They start over with each period.
    pub(super) fn build_folder(&self, directory: &Path) -> PathBuf {
        directory.join(format!("{BUILD_PREFIX}{}", self.period))
    }

    pub(super) fn remove_earlier_builds(&self, directory: &Path) {
        remove_earlier(directory, BUILD_PREFIX, self.period);
    }
}

/// Called with each snapshot.
pub(super) fn mark_used(directory: &Path) -> std::io::Result<()> {
    std::fs::write(directory.join(USED), b"1")
}

fn remove_earlier(directory: &Path, prefix: &str, first_kept: u64) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let period = entry.file_name().to_string_lossy()
            .strip_prefix(prefix).and_then(|period| period.parse::<u64>().ok());
        if period.is_some_and(|period| period < first_kept) {
            remove(&entry.path());
        }
    }
}

/// Removes what belongs to checkouts that nobody has worked in for two weeks.
pub fn remove_unused(home: &Path) {
    for entry in std::fs::read_dir(folder(home)).into_iter().flatten().flatten() {
        let used = std::fs::metadata(entry.path().join(USED)).or_else(|_| entry.metadata())
            .and_then(|metadata| metadata.modified());
        let is_old = used.ok().and_then(|used| used.elapsed().ok()).is_some_and(|age| age > UNUSED_AFTER);
        // Only a run in the private copy holds its lock.
        let is_free = std::fs::File::open(entry.path().join(COPY_LOCK)).map_or(true, |lock| lock.try_lock().is_ok());
        if is_old && is_free {
            remove(&entry.path());
        }
    }
}

/// A link to a folder is removed, never what it leads to. Another process can still read it, and then
/// the next one tries again.
fn remove(path: &Path) {
    let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
}
